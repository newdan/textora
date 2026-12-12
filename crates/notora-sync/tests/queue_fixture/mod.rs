use notora_core::Workspace;
use notora_sync::outbox::Outbox;
use notora_sync::store::{Source, Store};
use tempfile::TempDir;

pub struct Fixture {
    pub workspace: Workspace,
    pub store: Store,
    pub source: Source,
    _directory: TempDir,
}

impl Fixture {
    pub fn for_account(account: &str) -> Self {
        let directory = tempfile::tempdir().expect("创建临时工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example:5001", account).expect("选择来源");
        Self { _directory: directory, workspace, store, source }
    }

    pub fn queue(&self) -> Outbox<'_> {
        Outbox::open(&self.store).expect("打开发件箱")
    }
}

pub fn digest(contents: &str) -> String {
    blake3::hash(contents.as_bytes()).to_hex().to_string()
}
