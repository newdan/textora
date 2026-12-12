//! Exportable Note Station diagnostics contain only adapter-controlled fields.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

use serde::Serialize;

use crate::synology::{ApiCapability, Capabilities, Error, ErrorKind};

const MAX_OPERATIONS: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DiagnosticSnapshot {
    pub capabilities: Option<DiagnosticCapabilities>,
    pub operations: Vec<DiagnosticEntry>,
    pub omitted_operations: u64,
}

impl DiagnosticSnapshot {
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiagnosticCapabilities {
    pub auth: DiagnosticApi,
    pub compound: DiagnosticApi,
    pub application: DiagnosticApi,
    pub notebook: DiagnosticApi,
    pub note: DiagnosticApi,
}

impl From<&Capabilities> for DiagnosticCapabilities {
    fn from(capabilities: &Capabilities) -> Self {
        Self {
            auth: DiagnosticApi::from(&capabilities.auth),
            compound: DiagnosticApi::from(&capabilities.compound),
            application: DiagnosticApi::from(&capabilities.app),
            notebook: DiagnosticApi::from(&capabilities.notebook),
            note: DiagnosticApi::from(&capabilities.note),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DiagnosticApi {
    pub minimum_version: u16,
    pub maximum_version: u16,
    pub selected_version: u16,
    pub advertised: bool,
}

impl From<&ApiCapability> for DiagnosticApi {
    fn from(capability: &ApiCapability) -> Self {
        Self {
            minimum_version: capability.minimum_version,
            maximum_version: capability.maximum_version,
            selected_version: capability.selected_version,
            advertised: capability.advertised,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticOperation {
    Discovery,
    Login,
    AccessProbes,
    ApplicationAccess,
    NotebookAccess,
    NotebookList,
    NoteList,
    NoteDetail,
    AttachmentDownload,
    AttachmentVersionCheck,
    NoteCreate,
    NoteEdit,
    NoteMove,
    Logout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "unit", content = "value", rename_all = "snake_case")]
pub enum DiagnosticCount {
    Notebooks { total: usize, read_only: usize, read_write: usize, unknown: usize },
    Notes(usize),
    Attachments(usize),
    Bytes(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DiagnosticOutcome {
    Success {
        #[serde(skip_serializing_if = "Option::is_none")]
        count: Option<DiagnosticCount>,
    },
    Failure {
        error_kind: ErrorKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<i64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DiagnosticEntry {
    pub operation: DiagnosticOperation,
    pub elapsed_ms: u64,
    #[serde(flatten)]
    pub outcome: DiagnosticOutcome,
}

#[derive(Default)]
pub(crate) struct DiagnosticLog(Mutex<LogState>);

#[derive(Default)]
struct LogState {
    capabilities: Option<DiagnosticCapabilities>,
    operations: VecDeque<DiagnosticEntry>,
    omitted_operations: u64,
}

impl DiagnosticLog {
    pub(crate) fn snapshot(&self) -> DiagnosticSnapshot {
        let state = self.0.lock().expect("diagnostics lock guards plain data");
        DiagnosticSnapshot {
            capabilities: state.capabilities.clone(),
            operations: state.operations.iter().copied().collect(),
            omitted_operations: state.omitted_operations,
        }
    }

    pub(crate) fn set_capabilities(&self, capabilities: Option<&Capabilities>) {
        self.0.lock().expect("diagnostics lock guards plain data").capabilities =
            capabilities.map(DiagnosticCapabilities::from);
    }

    pub(crate) fn record<T>(
        &self,
        operation: DiagnosticOperation,
        started: Instant,
        result: &Result<T, Error>,
        count: impl FnOnce(&T) -> Option<DiagnosticCount>,
    ) {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let outcome = match result {
            Ok(value) => DiagnosticOutcome::Success { count: count(value) },
            Err(error) => {
                DiagnosticOutcome::Failure { error_kind: error.kind(), error_code: error.code() }
            }
        };
        let mut state = self.0.lock().expect("diagnostics lock guards plain data");
        if state.operations.len() == MAX_OPERATIONS {
            state.operations.pop_front();
            state.omitted_operations = state.omitted_operations.saturating_add(1);
        }
        state.operations.push_back(DiagnosticEntry { operation, elapsed_ms, outcome });
    }
}
