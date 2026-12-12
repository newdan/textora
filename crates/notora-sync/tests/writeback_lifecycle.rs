use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use notora_core::note_command::MoveNoteRequest;
use notora_core::{
    Catalog, NoteCommand, NoteId, Workspace, execute_note_command, move_to_trash,
    restore_from_trash,
};
use notora_sync::engine::{
    Attachment, Baseline, ConfirmedWrite, Detail, Disposition, Listing, PullControl, Reader,
    advance_confirmed_write, pull,
};
use notora_sync::outbox::{
    AttachmentIntent, Change, ChangeKind, Observation, Outbox, Phase, RemoteRevision,
    SavedRevision, UploadedAttachment,
};
use notora_sync::store::{Mapping, Source, Store};
use notora_sync::synology::NotebookAccess;
use notora_sync::writeback_lifecycle::{
    ConfirmationError, Decision, DeferredReason, Error, LifecycleCapabilities, LifecyclePolicy,
    LifecycleRequest, LocalConfirmation, MappingPolicy, MoveCapability, RecycleCapability,
    RecyclePolicy, RecycleReviewState, RecycleSelection, RemoteEvidence, WritebackPolicy, confirm,
    confirm_recycle_batch, plan, preview_recycle_batch,
};
use notora_sync::writeback_review::{
    SavedObservation, capture_observed_in_mapping, enqueue_selection,
};
use tempfile::TempDir;

const ORIGIN: &str = "origin-notebook";
const DESTINATION: &str = "destination-notebook";

struct Fixture {
    _directory: TempDir,
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
    source: Source,
    baseline: Baseline,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temporary workspace exists");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("workspace opens");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("real Catalog opens");
        let store = Store::open(&workspace).expect("state database opens");
        let source =
            store.select_source("https://nas.example:5001", "member").expect("source selects");
        for (id, path) in [(ORIGIN, "origin"), (DESTINATION, "destination")] {
            store.save_mapping(&source, &mapping(id, path)).expect("mapping is persisted");
        }
        pull(
            &workspace,
            &catalog,
            &store,
            &source,
            &FixtureReader(None),
            &PullControl::default(),
            |_| {},
        )
        .expect("first read establishes binding");
        let baseline = store.baselines(&source).expect("baseline reads").pop().expect("bound note");
        for directory in ["destination", "other", "origin/subfolder"] {
            fs::create_dir_all(workspace.root().join(directory))
                .expect("destination directory exists");
        }
        Self { _directory: directory, workspace, catalog, store, source, baseline }
    }

    fn move_note(&self, destination: &str) {
        execute_note_command(
            &self.workspace,
            &self.catalog,
            NoteCommand::Move(MoveNoteRequest {
                note_id: self.baseline.note_id,
                target_directory: PathBuf::from(destination),
            }),
        )
        .expect("domain move preserves note and Catalog");
    }

    fn remote(&self) -> RemoteRevision {
        RemoteRevision {
            notebook_id: self.baseline.notebook_id.clone(),
            object_id: self.baseline.object_id.clone(),
            version: self.baseline.version.clone(),
        }
    }

    fn plan(
        &self,
        policy: &LifecyclePolicy,
        remote: RemoteEvidence<'_>,
    ) -> Result<Decision, Error> {
        plan(self.request(policy, remote))
    }

    fn request<'a>(
        &'a self,
        policy: &'a LifecyclePolicy,
        remote: RemoteEvidence<'a>,
    ) -> LifecycleRequest<'a> {
        LifecycleRequest {
            store: &self.store,
            catalog: &self.catalog,
            source: &self.source,
            baseline: &self.baseline,
            policy,
            remote,
        }
    }
}

struct FixtureReader(Option<Listing>);

impl Reader for FixtureReader {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.0.clone().unwrap_or_else(listing)])
    }

    fn detail(&self, listing: &Listing) -> io::Result<Detail> {
        let html = "<p>笔记内容</p>";
        Ok(Detail {
            listing: listing.clone(),
            html: html.into(),
            metadata: serde_json::json!({
                "object_id": listing.object_id,
                "parent_id": listing.notebook_id,
                "ver": listing.version,
                "title": listing.title,
                "content": html,
            }),
            attachments: vec![],
        })
    }

    fn download(&self, _: &Detail, _: &Attachment, _: &mut dyn io::Write) -> io::Result<()> {
        panic!("lifecycle fixture has no attachments")
    }
}

fn listing() -> Listing {
    Listing {
        object_id: "remote-note".into(),
        notebook_id: ORIGIN.into(),
        version: "version-alpha".into(),
        title: "周会".into(),
        disposition: Disposition::Active,
    }
}

fn mapping(notebook_id: &str, directory: &str) -> Mapping {
    Mapping { notebook_id: notebook_id.into(), directory: directory.into() }
}

fn allowed() -> LifecyclePolicy {
    let mapping = MappingPolicy {
        access: NotebookAccess::ReadWrite,
        writeback: WritebackPolicy::Enabled,
        recycle: RecyclePolicy::Propagate,
    };
    LifecyclePolicy {
        mappings: BTreeMap::from([(ORIGIN.into(), mapping), (DESTINATION.into(), mapping)]),
        capabilities: LifecycleCapabilities {
            move_note: MoveCapability::Conditional,
            recycle: RecycleCapability::ConditionalRecoverable,
        },
    }
}

#[test]
fn recycle_batch_lists_every_object_and_queues_all_or_none_after_rechecking() {
    let fixture = Fixture::new();
    let mut second_listing = listing();
    second_listing.object_id = "another-note".into();
    second_listing.version = "version-beta".into();
    second_listing.title = "交接记录".into();
    pull(
        &fixture.workspace,
        &fixture.catalog,
        &fixture.store,
        &fixture.source,
        &FixtureReader(Some(second_listing.clone())),
        &PullControl::default(),
        |_| {},
    )
    .expect("导入第二篇测试笔记");
    let second = fixture
        .store
        .baselines(&fixture.source)
        .expect("读取绑定")
        .into_iter()
        .find(|baseline| baseline.object_id == second_listing.object_id)
        .expect("第二篇笔记绑定到本机");
    for note in [&fixture.baseline, &second] {
        move_to_trash(&fixture.workspace, &fixture.catalog, note.note_id)
            .expect("显式回收本机笔记");
    }
    let first_remote = fixture.remote();
    let second_remote = RemoteRevision {
        notebook_id: second.notebook_id.clone(),
        object_id: second.object_id.clone(),
        version: second.version.clone(),
    };
    let selection = [
        RecycleSelection {
            baseline: &fixture.baseline,
            remote: RemoteEvidence::Active(&first_remote),
        },
        RecycleSelection { baseline: &second, remote: RemoteEvidence::Active(&second_remote) },
    ];
    let policy = allowed();
    let preview = |policy, selection| {
        preview_recycle_batch(&fixture.store, &fixture.catalog, &fixture.source, policy, selection)
            .expect("只读预览批量回收")
    };
    let reviewed = preview(&policy, &selection);
    assert_eq!(
        reviewed.entries().iter().map(|entry| entry.title.as_str()).collect::<Vec<_>>(),
        ["周会", "交接记录"]
    );
    assert_eq!(reviewed.entries()[0].remote, first_remote);
    assert_eq!(reviewed.entries()[1].remote, second_remote);
    assert_eq!(reviewed.entries()[1].local_path, second.relative_path);
    assert!(
        reviewed.entries().iter().all(|entry| matches!(entry.state, RecycleReviewState::Ready))
    );
    let second_trash =
        fixture.catalog.trash_entry(second.note_id).expect("读取回收记录").expect("已移入回收站");
    let artifact = fixture.workspace.root().join(&second_trash.trash_relative_path);
    let original = fs::read(&artifact).expect("保存测试原件");
    let confirm = |reviewed| {
        confirm_recycle_batch(
            &fixture.store,
            &fixture.catalog,
            &fixture.source,
            &policy,
            &selection,
            reviewed,
        )
    };
    let outbox = Outbox::open(&fixture.store).expect("打开队列");
    let operations = || outbox.operations(&fixture.source).expect("读取整个队列");
    assert!(operations().is_empty());
    assert!(matches!(
        preview_recycle_batch(
            &fixture.store,
            &fixture.catalog,
            &fixture.source,
            &policy,
            &[selection[0], selection[0]]
        ),
        Err(ConfirmationError::InvalidRecycleSelection)
    ));

    let unavailable = LifecyclePolicy {
        capabilities: LifecycleCapabilities {
            recycle: RecycleCapability::Unavailable,
            ..policy.capabilities
        },
        ..policy.clone()
    };
    let unavailable_review = preview(&unavailable, &selection);
    assert!(unavailable_review.entries().iter().all(|entry| {
        entry.state == RecycleReviewState::Blocked(DeferredReason::CapabilityUnavailable)
    }));
    assert!(matches!(confirm(&unavailable_review), Err(ConfirmationError::NoAction)));
    fs::write(&artifact, vec![b'X'; original.len()]).expect("确认前替换同大小回收原件");
    assert!(matches!(confirm(&reviewed), Err(ConfirmationError::StaleReview)));
    assert!(operations().is_empty());
    fs::write(&artifact, original).expect("恢复原始回收文件");

    let blocked = preview(
        &policy,
        &[
            selection[0],
            RecycleSelection { baseline: &second, remote: RemoteEvidence::AccessRevoked },
        ],
    );
    assert_eq!(
        blocked.entries()[1].state,
        RecycleReviewState::Blocked(DeferredReason::AccessRevoked)
    );
    assert!(matches!(confirm(&blocked), Err(ConfirmationError::NoAction)));
    assert!(operations().is_empty());

    let database = rusqlite::Connection::open(
        fixture.workspace.metadata_directory().join("sync/state.sqlite3"),
    )
    .expect("打开本机故障注入连接");
    database
        .execute_batch(&format!(
            "CREATE TRIGGER reject_second_batch BEFORE INSERT ON outbox_operations
         WHEN new.note_id = '{}' BEGIN SELECT RAISE(ABORT, 'injected second insert failure'); END;",
            second.note_id,
        ))
        .expect("模拟第二笔事务插入失败");
    assert!(matches!(confirm(&reviewed), Err(ConfirmationError::Outbox(_))));
    assert!(operations().is_empty());
    database.execute_batch("DROP TRIGGER reject_second_batch").expect("恢复数据库写入");
    let queued = confirm(&reviewed).expect("一次登记完整批次");
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0].change.base.as_ref(), Some(&first_remote));
    assert_eq!(queued[1].change.base.as_ref(), Some(&second_remote));
    assert!(queued.iter().all(|operation| operation.change.kind == ChangeKind::Recycle));
    let archived = operations();
    let approval = archived[1].recycle_approval.as_ref().expect("重读队列时保留回收审批");
    assert_eq!(approval.trash_relative_path, second_trash.trash_relative_path);
    assert_eq!(approval.recycled_at, second_trash.deleted_at);
    assert_eq!(
        approval.trash_markdown_digest,
        blake3::hash(&fs::read(&artifact).expect("读取已批准原件")).to_hex().as_str()
    );
    assert_eq!(confirm(&reviewed).expect("重复确认复用原队列项"), queued);
    assert_eq!(operations(), queued);
}

#[test]
fn moving_inside_the_same_mapping_keeps_the_remote_notebook() {
    let fixture = Fixture::new();
    fixture.move_note("origin/subfolder");
    assert_eq!(
        fixture
            .plan(&LifecyclePolicy::default(), RemoteEvidence::NotListed)
            .expect("local move is classified"),
        Decision::Unchanged
    );

    let moved = fixture
        .catalog
        .active_note(fixture.baseline.note_id)
        .expect("Catalog reads")
        .expect("stable identity exists");
    assert!(moved.relative_path.starts_with("origin/subfolder"));
}

#[test]
fn cross_mapping_move_requires_current_versions_permissions_and_verified_capability() {
    let fixture = Fixture::new();
    fixture.move_note("destination");
    let remote = fixture.remote();
    let mut policy = allowed();
    let Decision::Move(intent) =
        fixture.plan(&policy, RemoteEvidence::Active(&remote)).expect("move is classified")
    else {
        panic!("expected a verified move proposal");
    };
    assert_eq!(intent.note_id, fixture.baseline.note_id);
    assert_eq!(intent.source, fixture.source);
    assert_eq!(intent.expected, remote);
    assert_eq!(intent.destination_notebook_id, DESTINATION);
    assert!(intent.local_path.starts_with("destination"));

    policy.capabilities.move_note = MoveCapability::Unavailable;
    assert_eq!(
        fixture.plan(&policy, RemoteEvidence::Active(&remote)).expect("unverified API is deferred"),
        Decision::Deferred(DeferredReason::CapabilityUnavailable)
    );
    policy.capabilities.move_note = MoveCapability::Conditional;
    policy.mappings.get_mut(DESTINATION).expect("mapped destination").access =
        NotebookAccess::ReadOnly;
    assert_eq!(
        fixture
            .plan(&policy, RemoteEvidence::Active(&remote))
            .expect("readonly destination is deferred"),
        Decision::Deferred(DeferredReason::PermissionDenied)
    );
    policy.mappings.get_mut(DESTINATION).expect("mapped destination").access =
        NotebookAccess::ReadWrite;
    let changed = RemoteRevision { version: "another-writer".into(), ..remote };
    assert_eq!(
        fixture
            .plan(&policy, RemoteEvidence::Active(&changed))
            .expect("new remote version is deferred"),
        Decision::Deferred(DeferredReason::RemoteChanged)
    );
}

#[test]
fn leaving_mapped_directories_requests_detachment_without_touching_either_copy() {
    let fixture = Fixture::new();
    fixture.move_note("other");
    let Decision::Detach(intent) =
        fixture.plan(&allowed(), RemoteEvidence::NotListed).expect("detach is classified")
    else {
        panic!("expected a local detach proposal");
    };
    assert_eq!(intent.note_id, fixture.baseline.note_id);
    assert_eq!(intent.expected, fixture.remote());
    assert!(intent.local_path.starts_with("other"));
    assert!(fixture.workspace.root().join(&intent.local_path).is_file());
    assert_eq!(
        fixture.store.baselines(&fixture.source).expect("binding stays intact"),
        [fixture.baseline]
    );
}

#[test]
fn only_a_controlled_trash_entry_and_explicit_opt_in_propose_recoverable_recycling() {
    let fixture = Fixture::new();
    let entry = move_to_trash(&fixture.workspace, &fixture.catalog, fixture.baseline.note_id)
        .expect("actual local trash operation succeeds");
    let remote = fixture.remote();
    let mut policy = allowed();
    policy.mappings.get_mut(ORIGIN).expect("mapped origin").recycle = RecyclePolicy::LocalOnly;
    assert_eq!(
        fixture
            .plan(&policy, RemoteEvidence::Active(&remote))
            .expect("default recycle policy is local"),
        Decision::Deferred(DeferredReason::RecyclingDisabled)
    );

    policy.mappings.get_mut(ORIGIN).expect("mapped origin").recycle = RecyclePolicy::Propagate;
    let Decision::Recycle(intent) =
        fixture.plan(&policy, RemoteEvidence::Active(&remote)).expect("recycle is classified")
    else {
        panic!("expected verified recoverable recycle proposal");
    };
    assert_eq!(intent.entry, entry);
    assert_eq!(intent.expected, remote);
    assert!(fixture.workspace.root().join(&entry.trash_relative_path).is_file());

    restore_from_trash(&fixture.workspace, &fixture.catalog, fixture.baseline.note_id)
        .expect("note recovers");
    assert_eq!(
        fixture.plan(&policy, RemoteEvidence::Active(&remote)).expect("restored note rechecks"),
        Decision::Unchanged
    );
}

#[test]
fn a_trash_catalog_row_without_a_recoverable_file_stays_local() {
    let fixture = Fixture::new();
    let entry = move_to_trash(&fixture.workspace, &fixture.catalog, fixture.baseline.note_id)
        .expect("actual local trash operation succeeds");
    fs::remove_file(fixture.workspace.root().join(&entry.trash_relative_path))
        .expect("trash artifact can disappear without a Catalog update");
    assert_eq!(
        fixture.catalog.trash_entry(fixture.baseline.note_id).expect("Catalog reads"),
        Some(entry),
    );
    assert_eq!(
        fixture
            .plan(&allowed(), RemoteEvidence::Active(&fixture.remote()))
            .expect("missing recovery file is classified"),
        Decision::Deferred(DeferredReason::UnverifiedTrash),
    );
}

#[test]
fn list_absence_revoked_access_and_unconfirmed_local_absence_are_never_recycling_events() {
    let gone = Fixture::new();
    fs::remove_file(gone.workspace.root().join(&gone.baseline.relative_path))
        .expect("simulate external file disappearance");
    assert_eq!(
        gone.plan(&allowed(), RemoteEvidence::Active(&gone.remote()))
            .expect("local file absence is deferred"),
        Decision::Deferred(DeferredReason::LocalMissing)
    );
    assert!(
        gone.catalog.trash_entry(gone.baseline.note_id).expect("trash query succeeds").is_none()
    );

    let trashed = Fixture::new();
    move_to_trash(&trashed.workspace, &trashed.catalog, trashed.baseline.note_id)
        .expect("explicit local recycle");
    for (evidence, deferred) in [
        (RemoteEvidence::NotListed, DeferredReason::RemoteUnconfirmed),
        (RemoteEvidence::AccessRevoked, DeferredReason::AccessRevoked),
        (RemoteEvidence::Recycled, DeferredReason::RemoteAlreadyRecycled),
    ] {
        assert_eq!(
            trashed.plan(&allowed(), evidence).expect("no remote recycle is inferred"),
            Decision::Deferred(deferred)
        );
    }
}

#[test]
fn changed_mapping_configuration_does_not_turn_an_unchanged_path_into_a_note_move() {
    let fixture = Fixture::new();
    fixture
        .store
        .save_mapping(&fixture.source, &mapping(ORIGIN, "remapped-origin"))
        .expect("origin changes");
    fixture
        .store
        .save_mapping(&fixture.source, &mapping(DESTINATION, "origin"))
        .expect("destination uses old location");
    assert_eq!(
        fixture
            .plan(&allowed(), RemoteEvidence::Active(&fixture.remote()))
            .expect("configuration change is classified"),
        Decision::Deferred(DeferredReason::OriginMappingChanged)
    );
    assert!(fixture.workspace.root().join(&fixture.baseline.relative_path).is_file());
    assert!(
        fixture.catalog.active_note(fixture.baseline.note_id).expect("Catalog reads").is_some()
    );
}

#[test]
fn an_outdated_or_foreign_binding_cannot_be_used_to_plan_a_write() {
    let fixture = Fixture::new();
    let mut stale = fixture.baseline.clone();
    stale.relative_path = Path::new("somewhere-else/old.md").to_path_buf();
    assert!(matches!(
        plan(LifecycleRequest {
            store: &fixture.store,
            catalog: &fixture.catalog,
            source: &fixture.source,
            baseline: &stale,
            policy: &allowed(),
            remote: RemoteEvidence::Active(&fixture.remote()),
        }),
        Err(Error::StaleBinding)
    ));
    fixture
        .store
        .select_source("https://another.example:5001", "other")
        .expect("other source selects");
    assert!(fixture.plan(&allowed(), RemoteEvidence::Active(&fixture.remote())).is_err());
}

#[test]
fn confirmed_move_queues_one_lifecycle_operation_using_the_verified_remote_baseline() {
    let fixture = Fixture::new();
    fixture.move_note("destination");
    let policy = allowed();
    let remote = fixture.remote();
    let request = || fixture.request(&policy, RemoteEvidence::Active(&remote));
    let reviewed = plan(request()).expect("preview verifies move");
    let Decision::Move(ref move_intent) = reviewed else {
        panic!("expected move preview");
    };
    let local_path = fixture.workspace.root().join(&move_intent.local_path);
    fs::write(&local_path, "本地已保存，远端移动不提交这段正文").expect("saved local edit exists");
    let digest = file_digest(&local_path);
    let saved = LocalConfirmation { note_id: fixture.baseline.note_id, markdown_digest: &digest };

    let operation = confirm(request(), &reviewed, saved).expect("confirmed move enters outbox");
    assert_eq!(operation.note_id, fixture.baseline.note_id);
    assert_eq!(operation.phase, Phase::Queued);
    assert_eq!(operation.change.kind, ChangeKind::Move);
    assert_eq!(operation.change.base, Some(remote.clone()));
    assert_eq!(operation.change.notebook_id, DESTINATION);
    let record = serde_json::to_value(&operation).expect("serialize durable approval");
    assert_eq!(record["move_approval"]["origin"]["directory"], "origin");
    assert_eq!(record["move_approval"]["destination"]["directory"], "destination");
    assert_eq!(
        record["move_approval"]["local_path"],
        move_intent.local_path.to_str().expect("fixture path")
    );
    assert_eq!(operation.change.revision.markdown_digest, fixture.baseline.markdown);
    assert_ne!(operation.change.revision.markdown_digest, digest);
    assert_eq!(
        confirm(request(), &reviewed, saved).expect("confirmation is idempotent").id,
        operation.id
    );
    assert_eq!(
        Outbox::open(&fixture.store)
            .expect("queue opens")
            .operations(&fixture.source)
            .expect("queue lists"),
        [operation]
    );
    assert_eq!(file_digest(&local_path), digest);
}

#[test]
fn move_releases_an_unsent_origin_edit_and_its_queued_successor() {
    let fixture = Fixture::new();
    let queue = Outbox::open(&fixture.store).expect("queue opens");
    let note_id = fixture.baseline.note_id;
    let remote = fixture.remote();
    let local_markdown = b"Saved draft\n\n![picture](local.png)\n";
    let markdown_digest = fixture.store.put_object(local_markdown).expect("draft object saves");
    let attachment_digest = fixture.store.put_object(b"saved image").expect("image object saves");
    let change = Change {
        kind: ChangeKind::Edit,
        base: Some(remote.clone()),
        notebook_id: ORIGIN.into(),
        revision: SavedRevision {
            title: fixture.baseline.title.clone(),
            markdown_digest: markdown_digest.clone(),
            attachments: vec![AttachmentIntent {
                name: "local.png".into(),
                digest: attachment_digest,
                markdown_targets: vec!["local.png".into()],
                local_path: Some("origin/local.png".into()),
            }],
        },
    };
    queue
        .enqueue_for_mapping(&fixture.source, note_id, change.clone(), &mapping(ORIGIN, "origin"))
        .expect("saved origin edit queues");
    let preparing = queue.claim(&fixture.source).expect("claim succeeds").expect("edit prepares");
    let successor = queue
        .enqueue_for_mapping(
            &fixture.source,
            note_id,
            Change {
                kind: ChangeKind::Rename,
                revision: SavedRevision { title: "New local title".into(), ..change.revision },
                ..change
            },
            &mapping(ORIGIN, "origin"),
        )
        .expect("newer origin revision queues behind preparing edit");
    assert_ne!(successor.id, preparing.id);

    fixture.move_note("destination");
    let policy = allowed();
    let request = || fixture.request(&policy, RemoteEvidence::Active(&remote));
    let reviewed = plan(request()).expect("move previews");
    let Decision::Move(intent) = &reviewed else { panic!("expected move preview") };
    let destination = fixture.workspace.root().join(&intent.local_path);
    fs::write(&destination, local_markdown).expect("moved file keeps local draft");
    let saved = LocalConfirmation { note_id, markdown_digest: &markdown_digest };
    let movement = confirm(request(), &reviewed, saved).expect("move can supersede unsent edits");

    assert_eq!(movement.change.kind, ChangeKind::Move);
    assert_eq!(movement.change.revision.markdown_digest, fixture.baseline.markdown);
    assert!(movement.change.revision.attachments.is_empty());
    assert_eq!(
        queue.operations(&fixture.source).expect("durable queue lists"),
        std::slice::from_ref(&movement)
    );
    assert_eq!(confirm(request(), &reviewed, saved).expect("repeat move confirms").id, movement.id);
    let reopened = Store::open(&fixture.workspace).expect("workspace reopens");
    let parked = Outbox::open(&reopened)
        .expect("outbox reopens")
        .archived_move_edits(&fixture.source, movement.id)
        .expect("archive survives reopening");
    assert_eq!(parked, [preparing, successor]);
    let saved_revision = &parked[0].change.revision;
    assert_eq!(
        reopened.object(&saved_revision.markdown_digest).expect("read archived body"),
        local_markdown
    );
    assert_eq!(
        reopened.object(&saved_revision.attachments[0].digest).expect("read archived attachment"),
        b"saved image"
    );
    assert_eq!(
        queue.claim(&fixture.source).expect("move can be claimed").expect("move is pending").id,
        movement.id
    );
    assert_eq!(fs::read(destination).expect("read moved draft"), local_markdown);
}

#[test]
fn move_keeps_a_conflicting_base_or_a_predecessor_that_already_uploaded() {
    for uploaded in [false, true] {
        let fixture = Fixture::new();
        let queue = Outbox::open(&fixture.store).expect("queue opens");
        let note_id = fixture.baseline.note_id;
        let remote = fixture.remote();
        let mut base = remote.clone();
        if !uploaded {
            base.version = "other-version".into();
        }
        let digest = fixture.store.put_object(b"new attachment").expect("object saves");
        let mut revision = SavedRevision {
            title: fixture.baseline.title.clone(),
            markdown_digest: fixture.baseline.markdown.clone(),
            attachments: vec![],
        };
        if uploaded {
            revision.attachments.push(AttachmentIntent {
                name: "asset.png".into(),
                digest: digest.clone(),
                markdown_targets: vec![],
                local_path: None,
            });
        }
        let origin_edit = queue
            .enqueue(
                &fixture.source,
                note_id,
                Change {
                    kind: ChangeKind::Edit,
                    notebook_id: ORIGIN.into(),
                    base: Some(base),
                    revision: revision.clone(),
                },
            )
            .expect("blocked predecessor is queued");
        if uploaded {
            let _ = queue.claim(&fixture.source).expect("claim succeeds");
            queue.begin_attachment(&fixture.source, origin_edit.id).expect("upload starts");
            queue
                .attachment_sent(
                    &fixture.source,
                    origin_edit.id,
                    UploadedAttachment {
                        file_id: "uploaded-file".into(),
                        reference: "asset-ref".into(),
                        digest,
                    },
                )
                .expect("upload has a persistent receipt");
        }
        queue
            .enqueue(
                &fixture.source,
                note_id,
                Change {
                    kind: ChangeKind::Rename,
                    notebook_id: ORIGIN.into(),
                    base: Some(remote.clone()),
                    revision,
                },
            )
            .expect("matching safe successor is queued");
        let pending = queue.operations(&fixture.source).expect("pending operations list");
        assert_eq!(pending.len(), 2);

        fixture.move_note("destination");
        let policy = allowed();
        let request = || fixture.request(&policy, RemoteEvidence::Active(&remote));
        let reviewed = plan(request()).expect("move previews");
        let saved = LocalConfirmation { note_id, markdown_digest: &fixture.baseline.markdown };
        assert!(matches!(
            confirm(request(), &reviewed, saved),
            Err(ConfirmationError::PendingLifecycleOperation)
        ));
        assert_eq!(queue.operations(&fixture.source).expect("whole queue is preserved"), pending);
    }
}

#[test]
fn parked_edit_is_held_after_move_until_explicit_destination_review() {
    let fixture = Fixture::new();
    let queue = Outbox::open(&fixture.store).expect("queue opens");
    let note_id = fixture.baseline.note_id;
    let remote = fixture.remote();
    let draft = b"A saved local edit\n";
    let digest = fixture.store.put_object(draft).expect("draft saves to immutable storage");
    let source_change = Change {
        kind: ChangeKind::Edit,
        notebook_id: ORIGIN.into(),
        base: Some(remote.clone()),
        revision: SavedRevision {
            title: fixture.baseline.title.clone(),
            markdown_digest: digest.clone(),
            attachments: vec![],
        },
    };
    let original = queue
        .enqueue_for_mapping(
            &fixture.source,
            note_id,
            source_change.clone(),
            &mapping(ORIGIN, "origin"),
        )
        .expect("origin edit is approved");
    fixture.move_note("destination");
    let policy = allowed();
    let request = || fixture.request(&policy, RemoteEvidence::Active(&remote));
    let reviewed = plan(request()).expect("move previews");
    let Decision::Move(intent) = &reviewed else { panic!("expected cross-mapping move") };
    let destination_path = fixture.workspace.root().join(&intent.local_path);
    fs::write(&destination_path, draft).expect("moved note contains saved edit");
    let movement =
        confirm(request(), &reviewed, LocalConfirmation { note_id, markdown_digest: &digest })
            .expect("move parks origin edit");
    let destination_mapping = mapping(DESTINATION, "destination");
    let destination = confirm_remote_move(&fixture, &movement, &remote);
    let premature_edit = Change {
        notebook_id: DESTINATION.into(),
        base: Some(destination.clone()),
        ..source_change
    };
    assert!(matches!(
        queue.enqueue_for_mapping(&fixture.source, note_id, premature_edit, &destination_mapping),
        Err(notora_sync::outbox::Error::ApprovalRequired)
    ));
    apply_move_checkpoint(&fixture, movement.id);
    let remote_markdown =
        fixture.store.object(&fixture.baseline.markdown).expect("remote body reads");
    fs::write(&destination_path, remote_markdown).expect("temporarily restore the remote body");
    let later_listing = Listing { version: "another-version".into(), ..moved_listing() };
    pull(
        &fixture.workspace,
        &fixture.catalog,
        &fixture.store,
        &fixture.source,
        &FixtureReader(Some(later_listing.clone())),
        &PullControl::default(),
        |_| {},
    )
    .expect("destination subsequently pulls a newer version");
    let baseline = fixture
        .store
        .baselines(&fixture.source)
        .expect("baselines list")
        .pop()
        .expect("binding remains");
    assert_eq!(baseline.version, later_listing.version);
    fs::write(&destination_path, draft).expect("save the draft again");

    let reopened = Store::open(&fixture.workspace).expect("workspace reopens");
    let queue = Outbox::open(&reopened).expect("queue reopens");
    reopened
        .enable_writeback_with_existing(&fixture.source, &destination_mapping, &[])
        .expect("destination allows observing saves");
    let capture = |digest| {
        capture_observed_in_mapping(
            &reopened,
            &fixture.catalog,
            &fixture.source,
            &destination_mapping,
            &[SavedObservation::Editor {
                note_id,
                relative_path: intent.local_path.clone(),
                digest,
            }],
        )
        .expect("saved observation succeeds")
    };
    assert!(capture(digest).is_empty());
    assert_eq!(queue.operations(&fixture.source).expect("queue lists").len(), 1);
    let reviewed = notora_sync::writeback_review::preview(
        &reopened,
        &fixture.catalog,
        &fixture.source,
        DESTINATION,
    )
    .expect("destination content can be reviewed");
    let approved =
        enqueue_selection(&reopened, &fixture.catalog, &fixture.source, &reviewed, &[note_id])
            .expect("explicit review in confirmed destination queues an edit")
            .pop()
            .expect("selected edit is reported")
            .operation
            .expect("edit is queued");
    assert_ne!(approved, original.id);
    let queued = queue
        .operations(&fixture.source)
        .expect("queue lists")
        .pop()
        .expect("approved edit is queued");
    assert_eq!(queued.id, approved);
    assert_eq!(
        queued.change.base,
        Some(RemoteRevision { version: baseline.version, ..destination })
    );
    let later = b"A later local edit\n";
    fs::write(&destination_path, later).expect("next save succeeds");
    assert_eq!(capture(blake3::hash(later).to_hex().to_string()).len(), 1);
    assert_eq!(
        queue.archived_move_edits(&fixture.source, movement.id).expect("archive lists"),
        [original]
    );
}

fn moved_listing() -> Listing {
    Listing { notebook_id: DESTINATION.into(), version: "moved-version".into(), ..listing() }
}

fn confirm_remote_move(
    fixture: &Fixture,
    movement: &notora_sync::outbox::Operation,
    origin: &RemoteRevision,
) -> RemoteRevision {
    let queue = Outbox::open(&fixture.store).expect("queue opens");
    let preparing = queue.claim(&fixture.source).expect("claim succeeds").expect("move claim");
    assert_eq!(preparing.id, movement.id);
    let expected = notora_sync::outbound_projection::prepare_move(
        &fixture.store,
        &fixture.baseline,
        &preparing,
    )
    .expect("request keeps original remote content")
    .expected;
    let destination = RemoteRevision {
        notebook_id: DESTINATION.into(),
        version: moved_listing().version,
        object_id: origin.object_id.clone(),
    };
    queue
        .begin_submission(&fixture.source, movement.id, Some(origin), expected.clone())
        .expect("submission persists");
    queue
        .submission_response(&fixture.source, movement.id, destination.clone())
        .expect("receipt persists");
    queue
        .confirm(
            &fixture.source,
            movement.id,
            Observation {
                remote: destination.clone(),
                content: expected,
                located_by_operation: None,
                attachment_names: Default::default(),
            },
        )
        .expect("remote movement confirms");
    destination
}

fn apply_move_checkpoint(fixture: &Fixture, operation_id: uuid::Uuid) {
    let reader = FixtureReader(None);
    let detail = reader.detail(&moved_listing()).expect("fixture reads moved detail");
    advance_confirmed_write(&ConfirmedWrite {
        workspace: &fixture.workspace,
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        operation_id,
        reader: &reader,
        detail: &detail,
    })
    .expect("confirmed movement publishes local checkpoint");
}

#[test]
fn newer_mapping_permission_or_remote_evidence_invalidates_a_move_preview() {
    let fixture = Fixture::new();
    fixture.move_note("destination");
    let mut policy = allowed();
    let remote = fixture.remote();
    let reviewed = fixture.plan(&policy, RemoteEvidence::Active(&remote)).expect("fresh preview");
    let digest = fixture.baseline.markdown.clone();
    let saved = LocalConfirmation { note_id: fixture.baseline.note_id, markdown_digest: &digest };

    policy.mappings.get_mut(DESTINATION).expect("destination exists").access =
        NotebookAccess::ReadOnly;
    assert!(matches!(
        confirm(fixture.request(&policy, RemoteEvidence::Active(&remote)), &reviewed, saved),
        Err(ConfirmationError::StaleReview)
    ));
    policy.mappings.get_mut(DESTINATION).expect("destination exists").access =
        NotebookAccess::ReadWrite;
    let changed = RemoteRevision { version: "new-nas-version".into(), ..remote.clone() };
    assert!(matches!(
        confirm(fixture.request(&policy, RemoteEvidence::Active(&changed)), &reviewed, saved),
        Err(ConfirmationError::StaleReview)
    ));
    fixture
        .store
        .save_mapping(&fixture.source, &mapping(DESTINATION, "elsewhere"))
        .expect("mapping changes");
    assert!(matches!(
        confirm(fixture.request(&policy, RemoteEvidence::Active(&remote)), &reviewed, saved),
        Err(ConfirmationError::StaleReview)
    ));
    assert!(
        Outbox::open(&fixture.store)
            .expect("queue opens")
            .operations(&fixture.source)
            .expect("queue lists")
            .is_empty()
    );
}

#[test]
fn confirmation_rejects_a_foreign_note_id_and_a_newer_saved_revision() {
    let fixture = Fixture::new();
    fixture.move_note("destination");
    let policy = allowed();
    let remote = fixture.remote();
    let request = || fixture.request(&policy, RemoteEvidence::Active(&remote));
    let reviewed = plan(request()).expect("fresh preview");
    let Decision::Move(ref move_intent) = reviewed else {
        panic!("expected move preview");
    };
    let local_path = fixture.workspace.root().join(&move_intent.local_path);
    let digest = file_digest(&local_path);

    let foreign = LocalConfirmation { note_id: NoteId::generate(), markdown_digest: &digest };
    assert!(matches!(confirm(request(), &reviewed, foreign), Err(ConfirmationError::WrongNote)));
    fs::write(&local_path, "审查过后才保存").expect("new saved revision exists");
    let old = LocalConfirmation { note_id: fixture.baseline.note_id, markdown_digest: &digest };
    assert!(matches!(
        confirm(request(), &reviewed, old),
        Err(ConfirmationError::LocalRevisionChanged)
    ));
    assert!(
        Outbox::open(&fixture.store)
            .expect("queue opens")
            .operations(&fixture.source)
            .expect("queue lists")
            .is_empty()
    );
}

#[test]
fn confirmed_recycle_checks_the_trash_bytes_and_restored_notes_invalidate_old_previews() {
    let fixture = Fixture::new();
    let source_file = fixture.workspace.root().join(&fixture.baseline.relative_path);
    fs::write(source_file, "本地改过但尚未推送的笔记内容")
        .expect("the local saved copy was changed");
    let entry = move_to_trash(&fixture.workspace, &fixture.catalog, fixture.baseline.note_id)
        .expect("local removal enters trash");
    let trash = fixture.workspace.root().join(&entry.trash_relative_path);
    let digest = file_digest(&trash);
    let saved = LocalConfirmation { note_id: entry.note_id, markdown_digest: &digest };
    let policy = allowed();
    let remote = fixture.remote();
    let request = || fixture.request(&policy, RemoteEvidence::Active(&remote));
    let reviewed = plan(request()).expect("recycle preview");

    restore_from_trash(&fixture.workspace, &fixture.catalog, entry.note_id)
        .expect("user undoes recycling while reviewing");
    assert!(matches!(confirm(request(), &reviewed, saved), Err(ConfirmationError::StaleReview)));
    move_to_trash(&fixture.workspace, &fixture.catalog, entry.note_id)
        .expect("user recycles the note again");
    let current = plan(request()).expect("new recycle preview");
    let operation = confirm(request(), &current, saved).expect("current recycle enters outbox");
    assert_eq!(operation.change.kind, ChangeKind::Recycle);
    assert_eq!(operation.change.notebook_id, ORIGIN);
    assert_eq!(operation.change.revision.markdown_digest, fixture.baseline.markdown);
    assert_eq!(file_digest(&trash), digest);
}

#[test]
fn detach_explicitly_requires_separate_confirmation_and_leaves_the_binding_in_place() {
    let fixture = Fixture::new();
    fixture.move_note("other");
    let policy = allowed();
    let request = || fixture.request(&policy, RemoteEvidence::NotListed);
    let reviewed = plan(request()).expect("detach preview");
    assert!(matches!(reviewed, Decision::Detach(_)));
    let saved = LocalConfirmation {
        note_id: fixture.baseline.note_id,
        markdown_digest: &fixture.baseline.markdown,
    };
    assert!(matches!(confirm(request(), &reviewed, saved), Err(ConfirmationError::SeparateDetach)));
    assert_eq!(
        fixture.store.baselines(&fixture.source).expect("binding reads"),
        [fixture.baseline]
    );
}

fn file_digest(path: &Path) -> String {
    blake3::hash(&fs::read(path).expect("the local artifact exists")).to_hex().to_string()
}
