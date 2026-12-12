use std::fs::{self, OpenOptions};
use std::path::Path;

use super::super::{ACCEPTED_MANIFEST, OFFICIAL_RETURN, check_originals, write_evidence};
use super::{
    Baseline, Catalog, ConfirmedManifest, Failure, FixtureReader, ItemState, MAPPING_DIRECTORY,
    Mapping, Outbox, PullControl, PullJob, PullScope, Store, Workspace, verify_offline_files,
    with_nas,
};
use crate::engine::{Item, Report};
use crate::store::Source;
use crate::synology::Session;
use crate::synology::write_contract::{self, NoteEdit, NoteRevision};
use crate::write_dispatch::nas_acceptance::{acceptance_grant, dedicated_notebook};

const WORKSPACE: &str = "incremental-pull-workspace";
const REMOTE_UPDATE: &str = "这是单篇增量验收的远端追加正文。";
const LOCAL_EDIT: &str = "\n\n另一篇验收笔记的本机修改。\n";
const UPDATE_STARTED: &str = "remote-update-started";
const UPDATE_VERIFIED: &str = "remote-update-verified.json";

#[test]
#[ignore = "prepares a new read-only workspace with two previously recorded synthetic NAS notes"]
fn dedicated_nas_prepare_incremental_pull() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let fixtures = Fixtures::open(journal)?;
        let root = journal.join(WORKSPACE);
        fs::create_dir(&root)?;
        let local = WorkspaceState::open(&root)?;
        let source = local.store.select_source(&connection.server, &connection.account)?;
        let mapping =
            Mapping { notebook_id: notebook.object_id, directory: MAPPING_DIRECTORY.into() };
        local.store.save_mapping(&source, &mapping)?;
        local.store.confirm_mappings(&source, &[mapping])?;
        let reader = fixtures.reader(session);
        let first = local.pull(&source, &reader, &PullControl::default())?;
        let initial = local.baselines(&source, &fixtures)?;
        if first.paused
            || first.items.len() != 2
            || first.items.iter().any(|item| item.state != ItemState::Applied)
            || initial.updated.version != fixtures.updated.version
            || initial.unchanged.version != fixtures.unchanged.version
        {
            return Err("两篇合成验收笔记未按已记录版本完成首次导入".into());
        }
        verify_offline_files(&local.workspace, &initial.updated)?;
        verify_offline_files(&local.workspace, &initial.unchanged)?;
        fs::write(
            local.workspace.root().join(&initial.unchanged.relative_path),
            local.edited_body(&initial.unchanged)?,
        )?;
        println!("两个已记录的合成对象均已导入。只在隔离工作区保存了对照笔记的本地改动。");
        Ok(())
    })
}

#[test]
#[ignore = "appends one paragraph to a previously recorded synthetic note in the dedicated NAS notebook"]
fn dedicated_nas_update_one_incremental_fixture() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let fixtures = Fixtures::open(journal)?;
        let local = WorkspaceState::reopen(journal)?;
        let source = local.source(connection)?;
        let before = local.baselines(&source, &fixtures)?;
        let current = session.note(&fixtures.updated.note_id, &notebook.object_id)?;
        let confirmed = check_originals(session, &current, &before.updated.title)?;
        if confirmed.version != before.updated.version
            || confirmed.version != fixtures.updated.version
            || confirmed.assets != fixtures.updated.assets
            || !current.summary.title.starts_with("Notora 写入往返验收 ")
            || !current.summary.title.ends_with(" 产品附件新建")
            || current.html.contains(REMOTE_UPDATE)
        {
            return Err("远端对象不再匹配已批准的合成样本，停止发出更新".into());
        }

        let grant = acceptance_grant(session, connection, &notebook)?;
        let revision = NoteRevision::new(&confirmed.note_id, current.raw["ver"].clone())?;
        let html = format!("{}<p>{REMOTE_UPDATE}</p>", current.html);
        let request = write_contract::edit(
            &revision,
            NoteEdit { html: Some(&html), ..NoteEdit::default() },
            &[],
        )?;
        session.confirm_detail(&current)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(journal.join(UPDATE_STARTED))?
            .sync_all()?;
        if !session.submit_conditional_edit_with_gate(
            &grant,
            connection,
            &notebook.object_id,
            &request,
            vec![],
            || true,
        )? {
            return Err("测试更新在发出请求前停止".into());
        }
        let changed = session.note(&confirmed.note_id, &notebook.object_id)?;
        let verified = check_originals(session, &changed, &before.updated.title)?;
        if verified.version == confirmed.version
            || changed.html != html
            || verified.assets != confirmed.assets
        {
            return Err("独立回读未能确认仅追加一段、推进版本并保留原件".into());
        }
        write_evidence(&journal.join(UPDATE_VERIFIED), &verified)?;
        println!("已定点更新一篇合成笔记。回读确认版本推进，原 HTML 片段及三份附件原件均保留。");
        Ok(())
    })
}

#[test]
#[ignore = "checks a protected local note while pulling one changed NAS fixture"]
fn dedicated_nas_stage_single_update_while_editor_is_protected() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        dedicated_notebook(session, &credentials.notebook)?;
        let fixtures = Fixtures::open(journal)?;
        load_verified_update(journal, &fixtures)?;
        let local = WorkspaceState::reopen(journal)?;
        let source = local.source(connection)?;
        let before = local.baselines(&source, &fixtures)?;
        let reader = fixtures.reader(session);
        let control = PullControl::default();
        control.protect([before.updated.note_id]);
        let report = local.pull(&source, &reader, &control)?;
        verify_report(&report, &before, ItemState::Deferred)?;
        let requests = reader.detail_requests.borrow();
        if requests.is_empty()
            || requests.iter().any(|id| id != &before.updated.object_id)
            || reader.downloads.borrow().iter().any(|id| id != &before.updated.object_id)
            || local.baselines(&source, &fixtures)? != before
            || fs::read(local.workspace.root().join(&before.updated.relative_path))?
                != local.store.object(&before.updated.markdown)?
        {
            return Err("编辑器保护期间发生了非目标传输或提前改动本地当前版本".into());
        }
        local.verify_unchanged(&before.unchanged, &source)?;
        println!("增量拉取只读取有变化的对象。编辑器受保护时暂缓发布，两篇本机正文均保留。");
        Ok(())
    })
}

#[test]
#[ignore = "reopens and publishes the staged single update using only its persisted original resources"]
fn dedicated_nas_reopen_and_publish_staged_single_update() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        dedicated_notebook(session, &credentials.notebook)?;
        let fixtures = Fixtures::open(journal)?;
        let expected = load_verified_update(journal, &fixtures)?;
        let local = WorkspaceState::reopen(journal)?;
        let source = local.source(connection)?;
        let before = local.baselines(&source, &fixtures)?;
        if before.updated.version != fixtures.updated.version {
            return Err("重开前的目标笔记基线与首次验收版本不同".into());
        }
        let reader = fixtures.reader(session);
        let report = local.pull(&source, &reader, &PullControl::default())?;
        verify_report(&report, &before, ItemState::Applied)?;
        let current = local.baselines(&source, &fixtures)?;
        let body = fs::read_to_string(local.workspace.root().join(&current.updated.relative_path))?;
        if current.updated.note_id != before.updated.note_id
            || current.updated.version != expected.version
            || current.updated.relative_path != before.updated.relative_path
            || current.unchanged != before.unchanged
            || !body.contains(REMOTE_UPDATE)
            || !reader.detail_requests.borrow().is_empty()
            || !reader.downloads.borrow().is_empty()
        {
            return Err("重开后未沿用暂存新版，或改变了本机身份、路径或对照基线".into());
        }
        verify_offline_files(&local.workspace, &current.updated)?;
        local.verify_unchanged(&before.unchanged, &source)?;
        println!(
            "再次登录并重开工作区后，暂存新版直接发布到原路径与原 NoteId，零详情读取、零附件下载。"
        );
        Ok(())
    })
}

struct Fixtures {
    updated: ConfirmedManifest,
    unchanged: ConfirmedManifest,
}

impl Fixtures {
    fn open(journal: &Path) -> Result<Self, Failure> {
        let updated: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        let unchanged: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(OFFICIAL_RETURN))?)?;
        if updated.note_id == unchanged.note_id {
            return Err("验收样本与对照对象必须不同".into());
        }
        Ok(Self { updated, unchanged })
    }

    fn reader<'a>(&self, session: &'a Session) -> FixtureReader<'a> {
        FixtureReader::new(session, [&self.updated.note_id, &self.unchanged.note_id])
    }
}

struct WorkspaceState {
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
}

#[derive(PartialEq, Eq)]
struct ObservedBaselines {
    updated: Baseline,
    unchanged: Baseline,
}

impl WorkspaceState {
    fn open(root: &Path) -> Result<Self, Failure> {
        let workspace = Workspace::open_or_initialize(root)?;
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))?;
        let store = Store::open(&workspace)?;
        Ok(Self { workspace, catalog, store })
    }

    fn reopen(journal: &Path) -> Result<Self, Failure> {
        let root = journal.join(WORKSPACE);
        if !root.is_dir() {
            return Err("缺少已建立的增量只读工作区".into());
        }
        Self::open(&root)
    }

    fn source(&self, connection: &Source) -> Result<Source, Failure> {
        let source = self.store.active_source()?.ok_or("找不到原验收来源")?;
        if source.server != connection.server || source.account != connection.account {
            return Err("登录来源与原验收工作区不符".into());
        }
        Ok(source)
    }

    fn baselines(
        &self,
        source: &Source,
        fixtures: &Fixtures,
    ) -> Result<ObservedBaselines, Failure> {
        let mut all = self.store.baselines(source)?;
        let updated = all
            .iter()
            .position(|base| base.object_id == fixtures.updated.note_id)
            .map(|index| all.swap_remove(index))
            .ok_or("工作区缺少更新目标的基线")?;
        let [unchanged] = all.try_into().map_err(|_| "工作区应恰好另有一篇基线")?;
        if unchanged.object_id != fixtures.unchanged.note_id {
            return Err("对照笔记与合成验收对象不符".into());
        }
        Ok(ObservedBaselines { updated, unchanged })
    }

    fn pull(
        &self,
        source: &Source,
        reader: &FixtureReader<'_>,
        control: &PullControl,
    ) -> Result<Report, Failure> {
        Ok(PullJob {
            workspace: &self.workspace,
            catalog: &self.catalog,
            store: &self.store,
            source,
            reader,
            control,
        }
        .run_reviewed(&PullScope::Full, |_| {})?)
    }

    fn edited_body(&self, original: &Baseline) -> Result<String, Failure> {
        let mut body = String::from_utf8(self.store.object(&original.markdown)?)?;
        body.push_str(LOCAL_EDIT);
        Ok(body)
    }

    fn verify_unchanged(&self, original: &Baseline, source: &Source) -> Result<(), Failure> {
        if fs::read_to_string(self.workspace.root().join(&original.relative_path))?
            != self.edited_body(original)?
            || self.catalog.active_notes()?.len() != 2
            || !self.store.conflicts(source)?.is_empty()
            || !Outbox::open(&self.store)?.operations(source)?.is_empty()
        {
            return Err("对照正文、本机笔记数量、冲突记录或只读队列发生意外变化".into());
        }
        verify_offline_files(&self.workspace, original)
    }
}

fn load_verified_update(journal: &Path, fixtures: &Fixtures) -> Result<ConfirmedManifest, Failure> {
    let update: ConfirmedManifest =
        serde_json::from_slice(&fs::read(journal.join(UPDATE_VERIFIED))?)?;
    if update.note_id != fixtures.updated.note_id
        || update.version == fixtures.updated.version
        || update.assets != fixtures.updated.assets
    {
        return Err("独立回读证据与合成样本的版本或附件不符".into());
    }
    Ok(update)
}

fn verify_report(
    report: &Report,
    before: &ObservedBaselines,
    update_state: ItemState,
) -> Result<(), Failure> {
    let has_item = |prior: &Baseline, state| {
        report.items.iter().any(|item: &Item| {
            item.object_id == prior.object_id
                && item.note_id == Some(prior.note_id)
                && item.state == state
        })
    };
    if report.paused
        || report.retry.is_some()
        || report.items.len() != 2
        || !has_item(&before.updated, update_state)
        || !has_item(&before.unchanged, ItemState::LocalOnly)
    {
        return Err("增量拉取状态未匹配目标更新与对照笔记本地编辑".into());
    }
    Ok(())
}
