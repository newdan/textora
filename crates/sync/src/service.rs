use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::{
    DeviceConfig, DeviceId, EventBatch, EventCursor, FolderConfig, FolderId, FolderStatus,
    InstanceInfo, RetryBackoff, RetryFailure, SyncError, SyncEvent, SyncthingClient,
};

pub enum SyncCommand {
    Probe { request_id: u64 },
    Refresh { request_id: u64, folders: Vec<FolderId> },
    ConfigureDevice { request_id: u64, config: DeviceConfig },
    ConfigureFolder { request_id: u64, config: FolderConfig },
    ReadDeviceConfig { request_id: u64, device_id: DeviceId },
    ReadFolderConfig { request_id: u64, folder_id: FolderId },
    ReadPendingFolders { request_id: u64 },
    EnsureManagedIgnores { request_id: u64, folder_id: FolderId },
    RepairManagedIgnores { request_id: u64, folder_id: FolderId },
    RemoveFolder { request_id: u64, folder_id: FolderId },
    PauseFolder { request_id: u64, folder_id: FolderId, paused: bool },
    PauseDevice { request_id: u64, device_id: DeviceId, paused: bool },
    ScanFolder { request_id: u64, folder_id: FolderId },
    Subscribe { cursor: EventCursor },
    Shutdown,
}

pub enum SyncResult {
    Probe { request_id: u64, outcome: Result<InstanceInfo, SyncError> },
    Refresh { request_id: u64, outcome: Result<Vec<(FolderId, FolderStatus)>, SyncError> },
    DeviceConfigured { request_id: u64, outcome: Result<DeviceConfig, SyncError> },
    FolderConfigured { request_id: u64, outcome: Result<FolderConfig, SyncError> },
    DeviceConfigRead { request_id: u64, outcome: Result<Option<DeviceConfig>, SyncError> },
    FolderConfigRead { request_id: u64, outcome: Result<Option<FolderConfig>, SyncError> },
    PendingFoldersRead { request_id: u64, outcome: Result<Vec<crate::PendingFolder>, SyncError> },
    IgnoresEnsured { request_id: u64, outcome: Result<Vec<String>, SyncError> },
    IgnoresRepaired { request_id: u64, outcome: Result<Vec<String>, SyncError> },
    FolderRemoved { request_id: u64, outcome: Result<(), SyncError> },
    FolderPaused { request_id: u64, outcome: Result<FolderConfig, SyncError> },
    DevicePaused { request_id: u64, outcome: Result<DeviceConfig, SyncError> },
    FolderScanned { request_id: u64, outcome: Result<(), SyncError> },
}

#[derive(Clone)]
struct Worker {
    client: Arc<SyncthingClient>,
    shutdown: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

pub struct SyncService {
    command_sender: mpsc::Sender<SyncCommand>,
    subscription_sender: mpsc::Sender<Option<EventCursor>>,
    result_receiver: mpsc::Receiver<SyncResult>,
    event_receiver: mpsc::Receiver<SyncEvent>,
    shutdown: Arc<AtomicBool>,
    command_thread: JoinHandle<()>,
    event_thread: JoinHandle<()>,
}

impl SyncService {
    pub fn spawn(client: SyncthingClient, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (command_sender, command_receiver) = mpsc::channel();
        let (subscription_sender, subscription_receiver) = mpsc::channel();
        let (result_sender, result_receiver) = mpsc::channel();
        let (event_sender, event_receiver) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let commands =
            Worker { client: Arc::new(client), shutdown: shutdown.clone(), wake: Arc::new(wake) };
        let events = commands.clone();
        let command_thread = thread::Builder::new()
            .name("textora-syncthing-command".to_owned())
            .spawn(move || commands.command_loop(command_receiver, result_sender))
            .expect("Syncthing command worker should start");
        let event_thread = thread::Builder::new()
            .name("textora-syncthing-event".to_owned())
            .spawn(move || events.event_loop(subscription_receiver, event_sender))
            .expect("Syncthing event worker should start");

        Self {
            command_sender,
            subscription_sender,
            result_receiver,
            event_receiver,
            shutdown,
            command_thread,
            event_thread,
        }
    }

    pub fn submit(&self, command: SyncCommand) -> Result<(), SyncError> {
        match command {
            SyncCommand::Subscribe { cursor } => self
                .subscription_sender
                .send(Some(cursor))
                .map_err(|_| SyncError::ConnectionRefused),
            SyncCommand::Shutdown => {
                self.shutdown.store(true, Ordering::Release);
                self.command_sender
                    .send(SyncCommand::Shutdown)
                    .map_err(|_| SyncError::ConnectionRefused)
            }
            command => self.command_sender.send(command).map_err(|_| SyncError::ConnectionRefused),
        }
    }

    pub fn try_recv(&self) -> Option<SyncResult> {
        self.result_receiver.try_recv().ok()
    }

    pub fn try_recv_event(&self) -> Option<SyncEvent> {
        self.event_receiver.try_recv().ok()
    }

    pub fn shutdown(self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.command_sender.send(SyncCommand::Shutdown);
        let _ = self.subscription_sender.send(None);
        for worker in [self.command_thread, self.event_thread] {
            worker.join().expect("Syncthing worker should stop cleanly");
        }
    }
}

const EVENT_TIMEOUT_SECONDS: u16 = 1;
const EMPTY_BATCH_DELAY: Duration = Duration::from_millis(50);
const SUBSCRIPTION_POLL: Duration = Duration::from_millis(100);

impl Worker {
    fn send<T>(&self, sender: &mpsc::Sender<T>, message: T) {
        if sender.send(message).is_ok() {
            (self.wake)();
        }
    }

    fn command_loop(self, receiver: mpsc::Receiver<SyncCommand>, sender: mpsc::Sender<SyncResult>) {
        use SyncCommand::*;
        let client = &self.client;
        while let Ok(command) = receiver.recv() {
            let result = match command {
                Probe { request_id } => SyncResult::Probe { request_id, outcome: client.probe() },
                Refresh { request_id, folders } => SyncResult::Refresh {
                    request_id,
                    outcome: folders
                        .into_iter()
                        .map(|folder| client.folder_status(&folder).map(|status| (folder, status)))
                        .collect(),
                },
                ConfigureDevice { request_id, config } => {
                    SyncResult::DeviceConfigured { request_id, outcome: client.put_device(&config) }
                }
                ConfigureFolder { request_id, config } => {
                    SyncResult::FolderConfigured { request_id, outcome: client.put_folder(&config) }
                }
                ReadDeviceConfig { request_id, device_id } => SyncResult::DeviceConfigRead {
                    request_id,
                    outcome: client.device_config(&device_id),
                },
                ReadFolderConfig { request_id, folder_id } => SyncResult::FolderConfigRead {
                    request_id,
                    outcome: client.folder_config(&folder_id),
                },
                ReadPendingFolders { request_id } => {
                    SyncResult::PendingFoldersRead { request_id, outcome: client.pending_folders() }
                }
                EnsureManagedIgnores { request_id, folder_id } => SyncResult::IgnoresEnsured {
                    request_id,
                    outcome: client.ensure_managed_ignores(&folder_id),
                },
                RepairManagedIgnores { request_id, folder_id } => SyncResult::IgnoresRepaired {
                    request_id,
                    outcome: client.repair_managed_ignores(&folder_id),
                },
                RemoveFolder { request_id, folder_id } => SyncResult::FolderRemoved {
                    request_id,
                    outcome: client.remove_folder(&folder_id),
                },
                PauseFolder { request_id, folder_id, paused } => SyncResult::FolderPaused {
                    request_id,
                    outcome: client.patch_folder_paused(&folder_id, paused),
                },
                PauseDevice { request_id, device_id, paused } => SyncResult::DevicePaused {
                    request_id,
                    outcome: client.set_device_paused(&device_id, paused),
                },
                ScanFolder { request_id, folder_id } => SyncResult::FolderScanned {
                    request_id,
                    outcome: client.scan_folder(&folder_id),
                },
                Shutdown => break,
                Subscribe { .. } => continue,
            };
            self.send(&sender, result);
            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
        }
    }

    fn event_loop(
        self,
        receiver: mpsc::Receiver<Option<EventCursor>>,
        sender: mpsc::Sender<SyncEvent>,
    ) {
        let mut cursor = match receive_subscription(&receiver, &self.shutdown) {
            Some(cursor) => cursor,
            None => return,
        };
        let mut backoff = RetryBackoff::new();

        while !self.shutdown.load(Ordering::Acquire) {
            while let Ok(subscription) = receiver.try_recv() {
                let Some(new_cursor) = subscription else { return };
                cursor = new_cursor;
            }

            let delay = match self.client.event_batch_since(cursor, EVENT_TIMEOUT_SECONDS) {
                Ok(EventBatch { next_cursor, events }) => {
                    backoff.reset();
                    // A forward gap can resume from the last seen ID after reporting the
                    // refresh. A rollback needs a new subscription with a reset cursor.
                    let requires_resubscribe =
                        next_cursor == cursor && events.contains(&SyncEvent::FullRefreshRequired);
                    cursor = next_cursor;
                    let emitted = !events.is_empty();
                    for event in events {
                        self.send(&sender, event);
                    }
                    if requires_resubscribe {
                        cursor = match receive_subscription(&receiver, &self.shutdown) {
                            Some(cursor) => cursor,
                            None => return,
                        };
                        continue;
                    }
                    if emitted {
                        continue;
                    }
                    EMPTY_BATCH_DELAY
                }
                Err(error) => match backoff.on_failure(retry_failure(&error)) {
                    crate::BackoffAction::RetryAfter(delay) => delay,
                    crate::BackoffAction::Stop => return,
                },
            };
            match interruptible_wait(&receiver, &self.shutdown, delay) {
                WaitOutcome::Continue => {}
                WaitOutcome::Resubscribe(new_cursor) => cursor = new_cursor,
                WaitOutcome::Stop => return,
            }
        }
    }
}

fn receive_subscription(
    receiver: &mpsc::Receiver<Option<EventCursor>>,
    shutdown: &AtomicBool,
) -> Option<EventCursor> {
    while !shutdown.load(Ordering::Acquire) {
        match interruptible_wait(receiver, shutdown, SUBSCRIPTION_POLL) {
            WaitOutcome::Resubscribe(cursor) => return Some(cursor),
            WaitOutcome::Stop => return None,
            WaitOutcome::Continue => {}
        }
    }
    None
}

enum WaitOutcome {
    Continue,
    Resubscribe(EventCursor),
    Stop,
}

fn interruptible_wait(
    receiver: &mpsc::Receiver<Option<EventCursor>>,
    shutdown: &AtomicBool,
    duration: Duration,
) -> WaitOutcome {
    match receiver.recv_timeout(duration) {
        Ok(Some(cursor)) => WaitOutcome::Resubscribe(cursor),
        Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => WaitOutcome::Stop,
        Err(mpsc::RecvTimeoutError::Timeout) if shutdown.load(Ordering::Acquire) => {
            WaitOutcome::Stop
        }
        Err(mpsc::RecvTimeoutError::Timeout) => WaitOutcome::Continue,
    }
}

fn retry_failure(error: &SyncError) -> RetryFailure {
    match error {
        SyncError::Authentication => RetryFailure::Authentication,
        SyncError::IncompatibleVersion { .. } => RetryFailure::IncompatibleVersion,
        SyncError::ConnectionRefused | SyncError::RequestTimeout { .. } => RetryFailure::Connection,
        _ => RetryFailure::Other,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use super::{SyncCommand, SyncResult, SyncService};
    use crate::client::test_server::{DEVICE_ID, MockServer};
    use crate::{EventCursor, FolderId, SyncError, SyncEvent, SyncEventKind};

    #[test]
    fn commands_are_serialized_and_results_keep_request_ids() {
        let server = MockServer::start(vec![
            (200, r#"{"version":"v2.1.1"}"#.into()),
            (200, format!(r#"{{"myID":"{DEVICE_ID}"}}"#)),
            (200, r#"{"state":"idle"}"#.into()),
            (200, r#"[{"id":1,"type":"FolderStateChanged","data":{}}]"#.into()),
        ]);
        let wake_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_counter = wake_count.clone();
        let service = SyncService::spawn(server.client(), move || {
            wake_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });

        service.submit(SyncCommand::Probe { request_id: 7 }).expect("probe should submit");
        let folder = FolderId::new("notes".to_owned()).expect("folder ID should parse");
        service
            .submit(SyncCommand::Refresh { request_id: 8, folders: vec![folder] })
            .expect("refresh should submit");
        let probe = receive_result(&service);
        assert!(matches!(probe, SyncResult::Probe { request_id: 7, outcome: Ok(_) }));
        let refresh = receive_result(&service);
        assert!(matches!(refresh, SyncResult::Refresh { request_id: 8, outcome: Ok(_) }));

        service
            .submit(SyncCommand::Subscribe { cursor: EventCursor(0) })
            .expect("subscription should submit");
        let event = receive_event(&service);
        assert_eq!(event, SyncEvent::Remote { id: 1, kind: SyncEventKind::FolderStateChanged });

        service.shutdown();
        let requests = server.join();
        assert!(requests[0].starts_with("GET /rest/system/version "));
        assert!(requests[1].starts_with("GET /rest/system/status "));
        assert!(requests[2].starts_with("GET /rest/db/status?folder=notes "));
        assert!(requests[3].starts_with("GET /rest/events?since=0&timeout=1 "));
        assert!(wake_count.load(std::sync::atomic::Ordering::Relaxed) >= 3);
    }

    #[test]
    fn failed_refresh_stops_at_first_error_and_keeps_the_next_request() {
        let server = MockServer::start(vec![(401, String::new()), (200, String::new())]);
        let service = SyncService::spawn(server.client(), || {});
        let folder = |name: &str| FolderId::new(name.into()).expect("valid folder");
        service
            .submit(SyncCommand::Refresh {
                request_id: 41,
                folders: vec![folder("first"), folder("skipped")],
            })
            .expect("queue refresh");
        service
            .submit(SyncCommand::ScanFolder { request_id: 42, folder_id: folder("next") })
            .expect("queue scan");
        assert!(matches!(
            receive_result(&service),
            SyncResult::Refresh { request_id: 41, outcome: Err(SyncError::Authentication) }
        ));
        assert!(matches!(
            receive_result(&service),
            SyncResult::FolderScanned { request_id: 42, outcome: Ok(()) }
        ));
        service.shutdown();
        let requests = server.join();
        assert!(requests[0].starts_with("GET /rest/db/status?folder=first "));
        assert!(requests[1].starts_with("POST /rest/db/scan?folder=next "));
    }

    fn receive_result(service: &SyncService) -> SyncResult {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = service.try_recv() {
                return result;
            }
            assert!(std::time::Instant::now() < deadline, "service result timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn receive_event(service: &SyncService) -> SyncEvent {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(event) = service.try_recv_event() {
                return event;
            }
            assert!(std::time::Instant::now() < deadline, "service event timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
