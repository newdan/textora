use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::{
    Catalog, ConfirmedManifest, Failure, LOST_SAMPLE, LostReceipt, Mapping, OFFICIAL_RETURN,
    Outbox, PullControl, PullJob, SessionReader, Store, Workspace, dedicated_notebook, originals,
    with_nas,
};
use crate::engine::{
    Attachment, Baseline, Detail, Inventory, ItemState, Listing, NoteStage, Progress, PullScope,
    Reader,
};
use crate::synology::Session;

mod incremental;

const WORKSPACE_DIRECTORY: &str = "readonly-pull-workspace";
const MAPPING_DIRECTORY: &str = "专用笔记本";
const LOCAL_ONLY_TEXT: &str = "\n\n这段合成正文只保存在本机。\n";

#[test]
#[ignore = "pulls only two recorded synthetic notes from the dedicated NAS, without content writes"]
fn dedicated_nas_readonly_import_and_repeat() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let (official, lost) = fixtures(journal, &notebook.object_id)?;
        let reader = FixtureReader::new(session, [&official.note_id, &lost.remote.object_id]);
        let root = journal.join(WORKSPACE_DIRECTORY);
        fs::create_dir(&root)?;
        let workspace = Workspace::open_or_initialize(&root)?;
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))?;
        let store = Store::open(&workspace)?;
        let source = store.select_source(&connection.server, &connection.account)?;
        let mapping =
            Mapping { notebook_id: notebook.object_id, directory: MAPPING_DIRECTORY.into() };
        store.save_mapping(&source, &mapping)?;
        store.confirm_mappings(&source, &[mapping])?;
        let job = PullJob {
            workspace: &workspace,
            catalog: &catalog,
            store: &store,
            source: &source,
            reader: &reader,
            control: &PullControl::default(),
        };
        let first = job.run_reviewed(&PullScope::Full, |_| {})?;
        let baselines = store.baselines(&source)?;
        if first.paused
            || first.items.len() != 2
            || first.items.iter().any(|item| item.state != ItemState::Applied)
            || baselines.len() != 2
        {
            return Err("两个指定合成对象未完整导入新工作区".into());
        }
        for baseline in &baselines {
            verify_offline_files(&workspace, baseline)?;
        }

        let mut transfers = 0;
        let repeat = job.run_reviewed(&PullScope::Full, |progress| {
            if matches!(
                progress,
                Progress::Note { stage: NoteStage::Reading | NoteStage::Attachment { .. }, .. }
            ) {
                transfers += 1;
            }
        })?;
        if repeat.paused
            || repeat.items.len() != 2
            || repeat.items.iter().any(|item| item.state != ItemState::Unchanged)
            || transfers != 0
            || !baselines.iter().all(|prior| {
                repeat.items.iter().any(|item| {
                    item.object_id == prior.object_id && item.note_id == Some(prior.note_id)
                })
            })
            || catalog.active_notes()?.len() != 2
            || !Outbox::open(&store)?.operations(&source)?.is_empty()
        {
            return Err("第二轮只读拉取产生详情读取、原件传输、身份变化或出站记录".into());
        }
        let edited = baselines
            .iter()
            .find(|baseline| {
                baseline.object_id == official.note_id && baseline.version == official.version
            })
            .ok_or("找不到与官方客户端确认版本匹配的本机基线")?;
        prepare_missing_attachment(&workspace, edited)?;
        println!(
            "新工作区只读导入两篇合成笔记并核对六份原件。第二轮零详情、零下载，两个本机身份保持一致。"
        );
        Ok(())
    })
}

#[test]
#[ignore = "reopens the isolated workspace and repairs a missing original under a new read-only session"]
fn dedicated_nas_readonly_reopen_and_retry_missing_attachment() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let (official, _) = fixtures(journal, &notebook.object_id)?;
        let root = journal.join(WORKSPACE_DIRECTORY);
        if !root.is_dir() {
            return Err("缺少此前建立的只读工作区".into());
        }
        let workspace = Workspace::open_or_initialize(&root)?;
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))?;
        let store = Store::open(&workspace)?;
        let source = store.active_source()?.ok_or("只读工作区没有原验收来源")?;
        if source.server != connection.server || source.account != connection.account {
            return Err("新会话与原验收工作区不是同一来源".into());
        }
        let baseline = store
            .baselines(&source)?
            .into_iter()
            .find(|entry| entry.object_id == official.note_id && entry.version == official.version)
            .ok_or("重开后找不到原同步基线")?;
        let path = workspace.root().join(&baseline.relative_path);
        let edited = fs::read_to_string(&path)?;
        if !edited.ends_with(LOCAL_ONLY_TEXT) || image_path(&workspace, &baseline)?.exists() {
            return Err("缺件或本地编辑测试条件不成立".into());
        }
        let job = PullJob {
            workspace: &workspace,
            catalog: &catalog,
            store: &store,
            source: &source,
            reader: &SessionReader::new(session),
            control: &PullControl::default(),
        };
        let retry = job.retry(&official.note_id, |_| {})?;
        let [item] = retry.items.as_slice() else {
            return Err("缺件重试处理了非目标笔记".into());
        };
        if item.note_id != Some(baseline.note_id)
            || item.state != ItemState::LocalOnly
            || fs::read_to_string(path)? != edited
            || !store.baselines(&source)?.contains(&baseline)
            || !store.conflicts(&source)?.is_empty()
            || !Outbox::open(&store)?.operations(&source)?.is_empty()
        {
            return Err("单篇重试改变了本机身份、正文、共同基线或只读状态".into());
        }
        verify_offline_files(&workspace, &baseline)?;
        println!(
            "重开工作区并重新登录后，只重试有缺件的合成笔记。补回原图，本机正文、NoteId 和共同基线保持一致。"
        );
        Ok(())
    })
}

fn fixtures(
    journal: &Path,
    notebook_id: &str,
) -> Result<(ConfirmedManifest, LostReceipt), Failure> {
    let official: ConfirmedManifest =
        serde_json::from_slice(&fs::read(journal.join(OFFICIAL_RETURN))?)?;
    let lost: LostReceipt = serde_json::from_slice(&fs::read(journal.join(LOST_SAMPLE))?)?;
    if lost.remote.notebook_id != notebook_id || official.note_id == lost.remote.object_id {
        return Err("两份本机验收记录与专用笔记本不匹配".into());
    }
    Ok((official, lost))
}

fn verify_offline_files(workspace: &Workspace, baseline: &Baseline) -> Result<(), Failure> {
    let mut actual = baseline
        .resources
        .iter()
        .map(|resource| fs::read(workspace.root().join(&resource.relative_path)))
        .collect::<Result<Vec<_>, _>>()?;
    actual.sort();
    let mut expected = originals("unused-for-local-files").map(|asset| asset.contents);
    expected.sort();
    let body = fs::read_to_string(workspace.root().join(&baseline.relative_path))?;
    let images = pulldown_cmark::Parser::new(&body)
        .filter(|event| {
            matches!(event, pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { .. }))
        })
        .count();
    if actual != expected || images != super::IMAGE_REFERENCES {
        return Err("离线原件或 Markdown 内嵌图片位置与合成样本不符".into());
    }
    Ok(())
}

fn prepare_missing_attachment(workspace: &Workspace, baseline: &Baseline) -> Result<(), Failure> {
    let path = workspace.root().join(&baseline.relative_path);
    let mut body = fs::read_to_string(&path)?;
    body.push_str(LOCAL_ONLY_TEXT);
    fs::write(path, body)?;
    fs::remove_file(image_path(workspace, baseline)?)?;
    Ok(())
}

fn image_path(workspace: &Workspace, baseline: &Baseline) -> Result<PathBuf, Failure> {
    let image = baseline
        .resources
        .iter()
        .find(|resource| resource.name == super::IMAGE_NAME)
        .ok_or("合成笔记的图片原件没有归档")?;
    Ok(workspace.root().join(&image.relative_path))
}

struct FixtureReader<'a> {
    session: SessionReader<'a>,
    objects: HashSet<String>,
    detail_requests: RefCell<Vec<String>>,
    downloads: RefCell<Vec<String>>,
}

impl<'a> FixtureReader<'a> {
    fn new(session: &'a Session, objects: [&str; 2]) -> Self {
        Self {
            session: SessionReader::new(session),
            objects: objects.map(str::to_owned).into(),
            detail_requests: RefCell::default(),
            downloads: RefCell::default(),
        }
    }
}

impl Reader for FixtureReader<'_> {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(self.inventory()?.listings)
    }

    fn inventory(&self) -> io::Result<Inventory> {
        let mut inventory = self.session.inventory()?;
        inventory.listings.retain(|listing| self.objects.contains(&listing.object_id));
        Ok(inventory)
    }

    fn detail(&self, listing: &Listing) -> io::Result<Detail> {
        self.detail_requests.borrow_mut().push(listing.object_id.clone());
        self.session.detail(listing)
    }

    fn download(
        &self,
        note: &Detail,
        attachment: &Attachment,
        destination: &mut dyn Write,
    ) -> io::Result<()> {
        self.downloads.borrow_mut().push(note.listing.object_id.clone());
        self.session.download(note, attachment, destination)
    }
}
