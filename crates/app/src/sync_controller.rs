use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use semver::Version;
use textora_sync::{
    ApiKey, DeviceConfig, EventCursor, FolderConfig, InstanceInfo, LoopbackEndpoint, PendingFolder,
    RemoteDeviceSpec, SYNCTHING_DYNAMIC_ADDRESS, SyncCommand, SyncError, SyncEvent, SyncResult,
    SyncService,
};

use crate::library_registry::{
    LibraryOrigin, LibraryRecord, LibraryRegistrationState, LibraryRegistry, ProvisioningStage,
};
use crate::sync_connection_store::{StoredSyncConnection, SyncConnectionStore};
use crate::sync_secret_store::{MacKeychainSecretStore, SyncSecretStore};

const DEFAULT_KEYCHAIN_ACCOUNT: &str = "default";
const SERVICE_POLL_INTERVAL: Duration = Duration::from_millis(5);
const CONTROLLER_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct RequestId(pub(crate) u64);

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SyncConnectionState {
    NotConfigured,
    Connecting,
    Connected { instance: InstanceInfo },
    AuthenticationRequired,
    Incompatible { found: Version },
    Unavailable { message: String },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SyncControllerSnapshot {
    pub(crate) connection: SyncConnectionState,
    pub(crate) endpoint: Option<String>,
    pub(crate) has_api_key: bool,
    pub(crate) last_request_id: Option<RequestId>,
    pub(crate) event_cursor: EventCursor,
    pub(crate) libraries: Vec<LibraryRecord>,
    pub(crate) pending_folders: Vec<PendingFolder>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SyncNotice {
    RemoteEvent(SyncEvent),
    LibraryError { request_id: RequestId, message: String },
    LocalError { message: String },
}

#[derive(Debug)]
pub(crate) enum SyncControllerError {
    InvalidApiKey,
    WorkerUnavailable,
}

impl fmt::Display for SyncControllerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidApiKey => formatter.write_str("invalid API key"),
            Self::WorkerUnavailable => formatter.write_str("Syncthing worker is unavailable"),
        }
    }
}

impl std::error::Error for SyncControllerError {}

enum ControllerCommand {
    Initialize { request_id: RequestId },
    Request { request_id: RequestId, request: SyncRequest },
    Shutdown,
}

pub(crate) enum SyncRequest {
    TestConnection { endpoint: LoopbackEndpoint, api_key: String },
    Configure { endpoint: LoopbackEndpoint, api_key: String },
    Library(LibraryCommand),
}

pub(crate) enum LibraryCommand {
    Publish { root: PathBuf, remote: RemoteDeviceSpec },
    Accept { invitation: PendingFolder, empty_root: PathBuf },
    Repair(String),
    Scan(String),
    Pause { library_id: String, paused: bool },
    RemoveMapping(String),
    Unregister(String),
}

enum ControllerResult {
    State { request_id: RequestId, state: SyncConnectionState },
    Probe { request_id: RequestId, outcome: Result<InstanceInfo, SyncError> },
    Metadata { endpoint: Option<String>, has_api_key: bool },
    PendingFolders { folders: Vec<PendingFolder> },
    Event(SyncEvent),
    Registry { libraries: Vec<LibraryRecord> },
    Library { request_id: RequestId, record: LibraryRecord },
    LibraryError { request_id: RequestId, message: String },
}

pub(crate) struct SyncController {
    command_sender: mpsc::Sender<ControllerCommand>,
    result_receiver: mpsc::Receiver<ControllerResult>,
    snapshot: SyncControllerSnapshot,
    notices: Vec<SyncNotice>,
    next_request_id: u64,
    worker: Option<JoinHandle<()>>,
}

impl SyncController {
    pub(crate) fn new_default(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::new(SyncConnectionStore::default(), Arc::new(MacKeychainSecretStore::new()), wake)
    }

    pub(crate) fn new(
        store: SyncConnectionStore,
        secret_store: Arc<dyn SyncSecretStore>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (command_sender, command_receiver) = mpsc::channel();
        let (result_sender, result_receiver) = mpsc::channel();
        let wake = Arc::new(wake);
        let worker = thread::Builder::new()
            .name("textora-syncthing-controller".to_owned())
            .spawn(move || {
                controller_worker(store, secret_store, command_receiver, result_sender, wake)
            })
            .expect("Syncthing controller worker should start");

        let mut controller = Self {
            command_sender,
            result_receiver,
            snapshot: SyncControllerSnapshot {
                connection: SyncConnectionState::Connecting,
                endpoint: None,
                has_api_key: false,
                last_request_id: None,
                event_cursor: EventCursor(0),
                libraries: Vec::new(),
                pending_folders: Vec::new(),
            },
            notices: Vec::new(),
            next_request_id: 1,
            worker: Some(worker),
        };
        let request_id = controller.allocate_request_id();
        if controller.command_sender.send(ControllerCommand::Initialize { request_id }).is_err() {
            controller.snapshot.connection = SyncConnectionState::Unavailable {
                message: "Syncthing controller worker is unavailable".to_owned(),
            };
        }
        controller
    }

    pub(crate) fn submit(
        &mut self,
        request: SyncRequest,
    ) -> Result<RequestId, SyncControllerError> {
        if let SyncRequest::TestConnection { api_key, .. }
        | SyncRequest::Configure { api_key, .. } = &request
        {
            ApiKey::new(api_key.clone()).map_err(|_| SyncControllerError::InvalidApiKey)?;
        }
        let configuring = matches!(request, SyncRequest::Configure { .. });
        let request_id = self.allocate_request_id();
        self.command_sender
            .send(ControllerCommand::Request { request_id, request })
            .map_err(|_| SyncControllerError::WorkerUnavailable)?;
        if configuring {
            self.snapshot.connection = SyncConnectionState::Connecting;
        }
        self.snapshot.last_request_id = Some(request_id);
        Ok(request_id)
    }

    pub(crate) fn snapshot(&self) -> &SyncControllerSnapshot {
        &self.snapshot
    }

    pub(crate) fn drain_background(&mut self) {
        while let Ok(result) = self.result_receiver.try_recv() {
            match result {
                ControllerResult::State { request_id, state } => {
                    self.snapshot.connection = state;
                    self.snapshot.last_request_id = Some(request_id);
                }
                ControllerResult::Metadata { endpoint, has_api_key } => {
                    self.snapshot.endpoint = endpoint;
                    self.snapshot.has_api_key = has_api_key;
                }
                ControllerResult::PendingFolders { folders } => {
                    self.snapshot.pending_folders = folders;
                }
                ControllerResult::Probe { request_id, outcome } => {
                    self.snapshot.connection = match outcome {
                        Ok(instance) => SyncConnectionState::Connected { instance },
                        Err(error) => Self::connection_state_for_error(&error),
                    };
                    self.snapshot.last_request_id = Some(request_id);
                }
                ControllerResult::Registry { libraries } => {
                    self.snapshot.libraries = libraries;
                }
                ControllerResult::Library { request_id, record } => {
                    replace_library(&mut self.snapshot.libraries, record);
                    self.snapshot.last_request_id = Some(request_id);
                }
                ControllerResult::LibraryError { request_id, message } => {
                    self.snapshot.last_request_id = Some(request_id);
                    self.notices.push(SyncNotice::LibraryError { request_id, message });
                }
                ControllerResult::Event(event) => {
                    if let SyncEvent::Remote { id, .. } = event {
                        self.snapshot.event_cursor =
                            EventCursor(self.snapshot.event_cursor.0.max(id));
                    }
                    self.notices.push(SyncNotice::RemoteEvent(event));
                }
            }
        }
    }

    pub(crate) fn drain_notices(&mut self) -> Vec<SyncNotice> {
        std::mem::take(&mut self.notices)
    }

    pub(crate) fn push_local_error(&mut self, message: String) {
        self.notices.push(SyncNotice::LocalError { message });
    }

    pub(crate) fn connection_state_for_error(error: &SyncError) -> SyncConnectionState {
        match error {
            SyncError::Authentication => SyncConnectionState::AuthenticationRequired,
            SyncError::IncompatibleVersion { found } => {
                SyncConnectionState::Incompatible { found: found.clone() }
            }
            _ => SyncConnectionState::Unavailable { message: error.to_string() },
        }
    }

    fn allocate_request_id(&mut self) -> RequestId {
        let request_id = RequestId(self.next_request_id);
        self.next_request_id = self.next_request_id.saturating_add(1);
        request_id
    }

    pub(crate) fn shutdown(mut self) {
        let _ = self.command_sender.send(ControllerCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            worker.join().expect("Syncthing controller worker should stop cleanly");
        }
    }
}

impl Drop for SyncController {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.command_sender.send(ControllerCommand::Shutdown);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

struct ControllerOutput {
    sender: mpsc::Sender<ControllerResult>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl ControllerOutput {
    fn send(&self, result: ControllerResult) {
        if self.sender.send(result).is_ok() {
            (self.wake)();
        }
    }

    fn registry(&self, registry: &LibraryRegistry) {
        self.send(ControllerResult::Registry { libraries: registry.records().cloned().collect() });
    }

    fn library(&self, request_id: RequestId, record: LibraryRecord) {
        self.send(ControllerResult::Library { request_id, record });
    }

    fn library_error(&self, request_id: RequestId, error: impl fmt::Display) {
        self.send(ControllerResult::LibraryError { request_id, message: error.to_string() });
    }

    fn state(&self, request_id: RequestId, state: SyncConnectionState) {
        self.send(ControllerResult::State { request_id, state });
    }

    fn probe(&self, request_id: RequestId, outcome: Result<InstanceInfo, SyncError>) {
        self.send(ControllerResult::Probe { request_id, outcome });
    }

    fn metadata(&self, endpoint: Option<String>, has_api_key: bool) {
        self.send(ControllerResult::Metadata { endpoint, has_api_key });
    }
}

struct ControllerWorker {
    store: SyncConnectionStore,
    secret_store: Arc<dyn SyncSecretStore>,
    output: ControllerOutput,
    registry: LibraryRegistry,
    service: Option<SyncService>,
    instance: Option<InstanceInfo>,
    next_service_request_id: u64,
}

fn controller_worker(
    store: SyncConnectionStore,
    secret_store: Arc<dyn SyncSecretStore>,
    receiver: mpsc::Receiver<ControllerCommand>,
    sender: mpsc::Sender<ControllerResult>,
    wake: Arc<dyn Fn() + Send + Sync + 'static>,
) {
    let output = ControllerOutput { sender, wake };
    let registry = LibraryRegistry::load(store.config_dir()).unwrap_or_else(|error| {
        output.library_error(RequestId(0), error);
        LibraryRegistry::new(store.config_dir())
    });
    output.registry(&registry);
    let mut worker = ControllerWorker {
        store,
        secret_store,
        output,
        registry,
        service: None,
        instance: None,
        next_service_request_id: 1,
    };
    loop {
        match receiver.recv_timeout(CONTROLLER_POLL_INTERVAL) {
            Ok(ControllerCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(ControllerCommand::Initialize { request_id }) => {
                worker.initialize_connection(request_id)
            }
            Ok(ControllerCommand::Request { request_id, request }) => {
                worker.execute(request_id, request)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        worker.drain_service();
    }
    worker.drain_service();
    if let Some(service) = worker.service {
        service.shutdown();
    }
}

fn unavailable(error: impl fmt::Display) -> SyncConnectionState {
    SyncConnectionState::Unavailable { message: error.to_string() }
}

impl ControllerWorker {
    fn execute(&mut self, request_id: RequestId, request: SyncRequest) {
        match request {
            SyncRequest::Configure { endpoint, api_key } => {
                self.configure_connection(request_id, endpoint, api_key)
            }
            SyncRequest::TestConnection { endpoint, api_key } => {
                let outcome = ApiKey::new(api_key)
                    .map_err(|_| SyncError::Authentication)
                    .and_then(|key| textora_sync::SyncthingClient::new(endpoint, key)?.probe());
                self.output.probe(request_id, outcome);
            }
            SyncRequest::Library(command) => {
                if let Err(error) = self.execute_library(request_id, command) {
                    self.output.library_error(request_id, error);
                }
            }
        }
    }

    fn initialize_connection(&mut self, request_id: RequestId) {
        let stored = match self.store.load() {
            Ok(Some(stored)) => stored,
            Ok(None) => {
                self.output.metadata(None, false);
                self.output.state(request_id, SyncConnectionState::NotConfigured);
                return;
            }
            Err(error) => {
                self.output.metadata(None, false);
                self.output.state(request_id, unavailable(error));
                return;
            }
        };
        let endpoint = stored.endpoint.as_str().to_owned();
        let api_key = match self.secret_store.load_api_key(&stored.keychain_account) {
            Ok(Some(api_key)) => api_key,
            Ok(None) => {
                self.output.metadata(Some(endpoint), false);
                self.output.state(request_id, SyncConnectionState::AuthenticationRequired);
                return;
            }
            Err(error) => {
                self.output.metadata(Some(endpoint), false);
                self.output.state(request_id, unavailable(error));
                return;
            }
        };
        self.output.metadata(Some(endpoint), true);
        self.start_service(request_id, stored.endpoint, api_key);
    }

    fn configure_connection(
        &mut self,
        request_id: RequestId,
        endpoint: LoopbackEndpoint,
        new_api_key: String,
    ) {
        let connection = StoredSyncConnection {
            endpoint: endpoint.clone(),
            keychain_account: DEFAULT_KEYCHAIN_ACCOUNT.to_owned(),
        };
        if let Err(error) =
            self.secret_store.save_api_key(&connection.keychain_account, &new_api_key)
        {
            self.output.state(request_id, unavailable(error));
            return;
        }
        if let Err(error) = self.store.save(&connection) {
            let _ = self.secret_store.delete_api_key(&connection.keychain_account);
            self.output.state(request_id, unavailable(error));
            return;
        }
        self.output.metadata(Some(endpoint.as_str().to_owned()), true);
        let api_key = match ApiKey::new(new_api_key) {
            Ok(api_key) => api_key,
            Err(_) => {
                self.output.state(request_id, SyncConnectionState::AuthenticationRequired);
                return;
            }
        };
        self.start_service(request_id, endpoint, api_key);
    }

    fn start_service(
        &mut self,
        request_id: RequestId,
        endpoint: LoopbackEndpoint,
        api_key: ApiKey,
    ) {
        if let Some(old_service) = self.service.take() {
            old_service.shutdown();
        }
        let client = match textora_sync::SyncthingClient::new(endpoint, api_key) {
            Ok(client) => client,
            Err(error) => {
                self.output.probe(request_id, Err(error));
                return;
            }
        };
        let new_service = SyncService::spawn(client, || {});
        if let Err(error) = new_service.submit(SyncCommand::Probe { request_id: request_id.0 }) {
            self.output.probe(request_id, Err(error));
            new_service.shutdown();
            return;
        }
        let _ = new_service.submit(SyncCommand::ReadPendingFolders { request_id: request_id.0 });
        self.output.state(request_id, SyncConnectionState::Connecting);
        self.service = Some(new_service);
    }

    fn drain_service(&mut self) {
        let Some(service) = &self.service else { return };
        while let Some(result) = service.try_recv() {
            match result {
                SyncResult::Probe { request_id, outcome } => {
                    if let Ok(probed_instance) = &outcome {
                        self.instance = Some(probed_instance.clone());
                    }
                    self.output.probe(RequestId(request_id), outcome);
                }
                SyncResult::Refresh { request_id, .. } => {
                    self.output.state(RequestId(request_id), SyncConnectionState::Connecting)
                }
                SyncResult::DeviceConfigured { .. }
                | SyncResult::FolderConfigured { .. }
                | SyncResult::DeviceConfigRead { .. }
                | SyncResult::FolderConfigRead { .. }
                | SyncResult::IgnoresEnsured { .. }
                | SyncResult::IgnoresRepaired { .. }
                | SyncResult::FolderRemoved { .. }
                | SyncResult::FolderPaused { .. }
                | SyncResult::DevicePaused { .. }
                | SyncResult::FolderScanned { .. } => {}
                SyncResult::PendingFoldersRead { outcome, .. } => {
                    if let Ok(folders) = outcome {
                        self.output.send(ControllerResult::PendingFolders { folders });
                    }
                }
            }
        }
        while let Some(event) = service.try_recv_event() {
            self.output.send(ControllerResult::Event(event));
        }
    }

    fn library_job(&mut self, request_id: RequestId) -> LibraryResult<LibraryJob<'_>> {
        Ok(LibraryJob {
            service: self.service.as_ref().ok_or("Syncthing connection is unavailable")?,
            registry: &mut self.registry,
            instance: &mut self.instance,
            next_id: &mut self.next_service_request_id,
            output: &self.output,
            request_id,
        })
    }

    fn execute_library(
        &mut self,
        request_id: RequestId,
        command: LibraryCommand,
    ) -> LibraryResult<()> {
        match command {
            LibraryCommand::Publish { root, remote } => {
                let mut job = self.library_job(request_id)?;
                let record = job.registry.register_published(root, &remote)?;
                job.register(record, Provision::Publish)
            }
            LibraryCommand::Accept { invitation, empty_root } => {
                let mut job = self.library_job(request_id)?;
                let record = job.accept_invitation(invitation, empty_root)?;
                job.register(record, Provision::Accept)
            }
            LibraryCommand::Repair(id) => {
                let mut job = self.library_job(request_id)?;
                job.update(job.lookup(&id)?, |job, record| job.provision(record, Provision::Repair))
            }
            LibraryCommand::Scan(id) => {
                let mut job = self.library_job(request_id)?;
                job.update(job.lookup(&id)?, |job, record| {
                    job.scan(record, EventDelivery::Deferred)?;
                    Ok(LibraryRegistrationState::Active)
                })
            }
            LibraryCommand::Pause { library_id, paused } => {
                let mut job = self.library_job(request_id)?;
                job.update(job.lookup(&library_id)?, |job, record| job.pause(record, paused))
            }
            LibraryCommand::Unregister(id) => {
                self.library_job(request_id)?.unregister(&id)?;
                self.remove_mapping(&id)
            }
            LibraryCommand::RemoveMapping(id) => self.remove_mapping(&id),
        }
    }

    fn remove_mapping(&mut self, id: &str) -> LibraryResult<()> {
        self.registry.remove(id).ok_or(MISSING_LIBRARY)?;
        self.registry.save()?;
        self.output.registry(&self.registry);
        Ok(())
    }
}

const MISSING_LIBRARY: &str = "library mapping was not found";
type LibraryResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, PartialEq)]
enum Provision {
    Publish,
    Accept,
    Repair,
}

#[derive(PartialEq)]
enum EventDelivery {
    Forward,
    Deferred,
}

struct LibraryJob<'a> {
    service: &'a SyncService,
    registry: &'a mut LibraryRegistry,
    instance: &'a mut Option<InstanceInfo>,
    next_id: &'a mut u64,
    output: &'a ControllerOutput,
    request_id: RequestId,
}

// Pair each command with its typed reply and reject results from other requests.
macro_rules! exchange {
    ($job:expr, $delivery:expr, $command:ident { $($field:ident),* } => $reply:ident) => {{
        let id = $job.submit(|request_id| SyncCommand::$command { request_id, $($field),* })?;
        $job.wait($delivery, |reply| match reply {
            SyncResult::$reply { request_id, outcome } if request_id == id => Some(outcome),
            _ => None,
        })
    }};
}

impl LibraryJob<'_> {
    fn submit(&mut self, build: impl FnOnce(u64) -> SyncCommand) -> Result<u64, SyncError> {
        let id = *self.next_id;
        *self.next_id = id.saturating_add(1);
        self.service.submit(build(id))?;
        Ok(id)
    }

    fn wait<T>(
        &self,
        delivery: EventDelivery,
        extract: impl Fn(SyncResult) -> Option<Result<T, SyncError>>,
    ) -> Result<T, SyncError> {
        loop {
            if let Some(reply) = self.service.try_recv() {
                if let Some(outcome) = extract(reply) {
                    return outcome;
                }
                continue;
            }
            if delivery == EventDelivery::Forward
                && let Some(event) = self.service.try_recv_event()
            {
                self.output.send(ControllerResult::Event(event));
                continue;
            }
            thread::sleep(SERVICE_POLL_INTERVAL);
        }
    }

    fn lookup(&self, id: &str) -> LibraryResult<LibraryRecord> {
        Ok(self.registry.get(id).ok_or(MISSING_LIBRARY)?.clone())
    }

    fn accept_invitation(
        &mut self,
        invitation: PendingFolder,
        empty_root: PathBuf,
    ) -> LibraryResult<LibraryRecord> {
        let root = self.registry.canonical_empty_root(&empty_root)?;
        let offers =
            exchange!(self, EventDelivery::Forward, ReadPendingFolders {} => PendingFoldersRead)?;
        let folder_id = invitation.folder_id;
        let offer = find_invitation(&offers, folder_id.as_str(), invitation.offered_by.as_str())
            .ok_or("remote folder invitation was not found")?;
        let remote = RemoteDeviceSpec {
            device_id: offer.offered_by.clone(),
            name: offer.label.clone().unwrap_or_else(|| folder_id.as_str().to_owned()),
            addresses: Vec::new(),
        };
        Ok(self.registry.register_accepted_remote(root, folder_id, &remote)?)
    }

    fn register(&mut self, record: LibraryRecord, mode: Provision) -> LibraryResult<()> {
        if let Err(error) = self.registry.save() {
            self.registry.remove(&record.library_id);
            return Err(error.into());
        }
        self.output.library(self.request_id, record.clone());
        self.update(record, |job, record| job.provision(record, mode))
    }

    fn checkpoint(&mut self, record: &LibraryRecord) -> LibraryResult<()> {
        let saved = self
            .registry
            .get_mut(&record.library_id)
            .ok_or("library mapping disappeared during provisioning")?;
        saved.clone_from(record);
        self.registry.save()?;
        Ok(())
    }

    fn update(
        &mut self,
        mut record: LibraryRecord,
        operation: impl FnOnce(&mut Self, &mut LibraryRecord) -> LibraryResult<LibraryRegistrationState>,
    ) -> LibraryResult<()> {
        let outcome = operation(self, &mut record).and_then(|state| {
            record.state = state;
            self.checkpoint(&record)
        });
        if let Err(error) = &outcome {
            self.fail(&record.library_id, error);
        } else {
            self.output.library(self.request_id, record);
        }
        outcome
    }

    fn fail(&mut self, id: &str, error: &dyn fmt::Display) {
        if let Some(record) = self.registry.get_mut(id) {
            record.state = LibraryRegistrationState::Error { message: error.to_string() };
            let failed = record.clone();
            let _ = self.registry.save();
            self.output.library(self.request_id, failed);
        }
    }

    fn provision(
        &mut self,
        record: &mut LibraryRecord,
        mode: Provision,
    ) -> LibraryResult<LibraryRegistrationState> {
        let local = self.local_instance()?;
        self.prepare_device(record, mode)?;
        self.prepare_folder(record, mode, local)?;
        let folder_id = record.folder_id.clone();
        if mode == Provision::Repair {
            exchange!(self, EventDelivery::Deferred, RepairManagedIgnores { folder_id } => IgnoresRepaired)?;
        } else {
            exchange!(self, EventDelivery::Forward, EnsureManagedIgnores { folder_id } => IgnoresEnsured)?;
        }
        self.scan(record, EventDelivery::Forward)?;
        if mode == Provision::Accept {
            // Persist the scanned mapping before marking the invitation active.
            self.checkpoint(record)?;
        }
        Ok(match record.origin {
            LibraryOrigin::Published => LibraryRegistrationState::Provisioning {
                stage: ProvisioningStage::AwaitingRemoteAcceptance,
            },
            LibraryOrigin::AcceptedRemote => LibraryRegistrationState::Active,
        })
    }

    fn local_instance(&mut self) -> Result<InstanceInfo, SyncError> {
        if let Some(instance) = self.instance.as_ref() {
            return Ok(instance.clone());
        }
        let instance = exchange!(self, EventDelivery::Forward, Probe {} => Probe)?;
        *self.instance = Some(instance.clone());
        Ok(instance)
    }

    fn prepare_device(&mut self, record: &mut LibraryRecord, mode: Provision) -> LibraryResult<()> {
        if mode != Provision::Repair {
            let device_id = record.remote.device_id.clone();
            let existing = exchange!(
                self, EventDelivery::Forward, ReadDeviceConfig { device_id } => DeviceConfigRead
            )?;
            if mode == Provision::Accept {
                record.remote.addresses = existing
                    .as_ref()
                    .map(|device| device.addresses.clone())
                    .unwrap_or_else(|| vec![SYNCTHING_DYNAMIC_ADDRESS.to_owned()]);
                self.checkpoint(record)?;
                if existing.is_some() {
                    return Ok(());
                }
            } else if existing.is_some() {
                return Err(
                    "remote device already exists; explicit configuration confirmation is required"
                        .into(),
                );
            }
        }
        let remote = &record.remote;
        let config = DeviceConfig::new(
            remote.device_id.clone(),
            remote.name.clone(),
            remote.addresses.clone(),
            false,
        );
        exchange!(self, EventDelivery::Forward, ConfigureDevice { config } => DeviceConfigured)?;
        if mode == Provision::Repair {
            return Ok(());
        }
        record.device_created_by_textora = true;
        if mode == Provision::Publish {
            record.state = LibraryRegistrationState::Provisioning {
                stage: ProvisioningStage::RegisteringFolder,
            };
        }
        self.checkpoint(record)
    }

    fn prepare_folder(
        &mut self,
        record: &mut LibraryRecord,
        mode: Provision,
        local: InstanceInfo,
    ) -> LibraryResult<()> {
        if mode != Provision::Repair {
            let folder_id = record.folder_id.clone();
            let existing = exchange!(
                self, EventDelivery::Forward, ReadFolderConfig { folder_id } => FolderConfigRead
            )?;
            if existing.is_some() {
                let message = if mode == Provision::Publish {
                    "folder ID already exists; explicit configuration confirmation is required"
                } else {
                    "folder already exists locally; explicit configuration confirmation is required"
                };
                return Err(message.into());
            }
        }
        let label = if mode == Provision::Accept {
            record.remote.name.clone()
        } else {
            folder_label(&record.root, &record.library_id)
        };
        let config = FolderConfig::new(
            record.folder_id.clone(),
            label,
            record.root.clone(),
            false,
            vec![local.device_id, record.remote.device_id.clone()],
        );
        exchange!(self, EventDelivery::Forward, ConfigureFolder { config } => FolderConfigured)?;
        if mode == Provision::Publish {
            record.folder_created_by_textora = true;
            record.state = LibraryRegistrationState::Provisioning {
                stage: ProvisioningStage::ConfiguringIgnores,
            };
            self.checkpoint(record)?;
        }
        Ok(())
    }

    fn scan(&mut self, record: &LibraryRecord, delivery: EventDelivery) -> Result<(), SyncError> {
        let folder_id = record.folder_id.clone();
        exchange!(self, delivery, ScanFolder { folder_id } => FolderScanned)
    }

    fn pause(
        &mut self,
        record: &LibraryRecord,
        paused: bool,
    ) -> LibraryResult<LibraryRegistrationState> {
        let folder_id = record.folder_id.clone();
        exchange!(self, EventDelivery::Deferred, PauseFolder { folder_id, paused } => FolderPaused)?;
        Ok(if paused { LibraryRegistrationState::Paused } else { LibraryRegistrationState::Active })
    }

    fn unregister(&mut self, id: &str) -> LibraryResult<()> {
        let folder_id = self.lookup(id)?.folder_id;
        // A submission failure leaves the mapping alone. A failed remote removal marks it in error.
        let submitted =
            self.submit(|request_id| SyncCommand::RemoveFolder { request_id, folder_id })?;
        self.wait(EventDelivery::Deferred, |reply| match reply {
            SyncResult::FolderRemoved { request_id, outcome } if request_id == submitted => {
                Some(outcome)
            }
            _ => None,
        })
        .inspect_err(|error| self.fail(id, error))?;
        Ok(())
    }
}

pub(crate) fn find_invitation<'a>(
    offers: &'a [PendingFolder],
    folder_id: &str,
    offered_by: &str,
) -> Option<&'a PendingFolder> {
    offers.iter().find(|offer| {
        offer.folder_id.as_str() == folder_id && offer.offered_by.as_str() == offered_by
    })
}

fn folder_label(root: &std::path::Path, fallback: &str) -> String {
    root.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback.to_owned())
}

fn replace_library(libraries: &mut Vec<LibraryRecord>, record: LibraryRecord) {
    if let Some(existing) =
        libraries.iter_mut().find(|existing| existing.library_id == record.library_id)
    {
        *existing = record;
    } else {
        libraries.push(record);
    }
}

#[cfg(test)]
mod workflow_tests;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use textora_sync::{ApiKey, LoopbackEndpoint, SyncError};

    use super::{SyncConnectionState, SyncController, SyncControllerError, SyncRequest};
    use crate::sync_connection_store::{StoredSyncConnection, SyncConnectionStore};
    use crate::sync_secret_store::{SyncSecretStore, SyncSecretStoreError};

    #[test]
    fn invitation_lookup_distinguishes_devices_offering_the_same_folder() {
        use textora_sync::{DeviceId, FolderId, PendingFolder};
        let offer = |group: &str| PendingFolder {
            folder_id: FolderId::new("shared".to_owned()).expect("valid fixture folder"),
            offered_by: DeviceId::parse([group; 8].join("-")).expect("valid fixture device"),
            label: None,
        };
        let offers = [offer("ABCDEFG"), offer("HIJKLMN")];
        let device = offers[1].offered_by.as_str();
        assert_eq!(super::find_invitation(&offers, "shared", device), Some(&offers[1]));
        assert_eq!(super::find_invitation(&offers[..1], "shared", device), None);
    }

    impl SyncController {
        pub(crate) fn for_test(directory: &tempfile::TempDir) -> Self {
            Self::new(
                SyncConnectionStore::new(directory.path().into()),
                Arc::new(FakeSecretStore::empty()),
                || {},
            )
        }
    }

    struct FakeSecretStore {
        value: Mutex<Option<String>>,
    }

    impl FakeSecretStore {
        fn empty() -> Self {
            Self { value: Mutex::new(None) }
        }
    }

    impl SyncController {
        pub(crate) fn isolated_for_test(directory: &std::path::Path) -> Self {
            Self::new(
                SyncConnectionStore::new(directory.to_owned()),
                Arc::new(FakeSecretStore::empty()),
                || {},
            )
        }
    }

    impl SyncSecretStore for FakeSecretStore {
        fn load_api_key(&self, _account: &str) -> Result<Option<ApiKey>, SyncSecretStoreError> {
            let value = self.value.lock().expect("fake secret lock should work").clone();
            value
                .map(|secret| ApiKey::new(secret).map_err(|_| SyncSecretStoreError::InvalidSecret))
                .transpose()
        }

        fn save_api_key(
            &self,
            _account: &str,
            new_secret: &str,
        ) -> Result<(), SyncSecretStoreError> {
            self.value.lock().expect("fake secret lock should work").replace(new_secret.to_owned());
            Ok(())
        }

        fn delete_api_key(&self, _account: &str) -> Result<(), SyncSecretStoreError> {
            self.value.lock().expect("fake secret lock should work").take();
            Ok(())
        }
    }

    fn wait_for_state(controller: &mut SyncController, expected: fn(&SyncConnectionState) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            controller.drain_background();
            if expected(&controller.snapshot().connection) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "controller state timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn missing_secret_maps_to_authentication_required_without_blocking_constructor() {
        let directory = tempfile::tempdir().expect("temporary config directory should exist");
        let store = SyncConnectionStore::new(directory.path().to_owned());
        store
            .save(&StoredSyncConnection {
                endpoint: LoopbackEndpoint::parse("http://127.0.0.1:8384")
                    .expect("endpoint should parse"),
                keychain_account: "account".to_owned(),
            })
            .expect("connection metadata should save");
        let secret_store = Arc::new(FakeSecretStore::empty());
        let mut controller = SyncController::new(store, secret_store, || {});

        wait_for_state(&mut controller, |state| {
            matches!(state, SyncConnectionState::AuthenticationRequired)
        });
        controller.shutdown();
    }

    #[test]
    fn invalid_api_key_is_rejected_before_background_submission() {
        let directory = tempfile::tempdir().expect("temporary config directory should exist");
        let mut controller = SyncController::for_test(&directory);

        let endpoint =
            LoopbackEndpoint::parse("http://127.0.0.1:8384").expect("endpoint should parse");
        for request in [
            SyncRequest::Configure { endpoint: endpoint.clone(), api_key: "   ".into() },
            SyncRequest::TestConnection { endpoint, api_key: String::new() },
        ] {
            let error = controller.submit(request).expect_err("blank API key should be rejected");
            assert!(matches!(error, SyncControllerError::InvalidApiKey));
            assert_eq!(controller.snapshot().last_request_id, None);
        }
        controller.shutdown();
    }

    #[test]
    fn probe_errors_map_to_stable_connection_states() {
        assert!(matches!(
            SyncController::connection_state_for_error(&SyncError::Authentication),
            SyncConnectionState::AuthenticationRequired
        ));
        assert!(matches!(
            SyncController::connection_state_for_error(&SyncError::IncompatibleVersion {
                found: semver::Version::new(2, 2, 0)
            }),
            SyncConnectionState::Incompatible { .. }
        ));
        assert!(matches!(
            SyncController::connection_state_for_error(&SyncError::ConnectionRefused),
            SyncConnectionState::Unavailable { .. }
        ));
    }
}
