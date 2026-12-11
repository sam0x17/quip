#![allow(dead_code)]

use quip_tools::*;
use quip_types::{BlobRef, ContentBlock, ProcessIdentity};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{Cursor, Read},
    os::unix::fs::PermissionsExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Default)]
pub struct MemoryArtifacts {
    bytes: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemoryArtifacts {
    pub fn bytes(&self, reference: &BlobRef) -> Vec<u8> {
        self.bytes.lock().unwrap()[&reference.sha256].clone()
    }
}

impl ArtifactSink for MemoryArtifacts {
    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        max_bytes: u64,
    ) -> Result<BlobRef, ToolError> {
        let mut bytes = Vec::new();
        reader
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_bytes {
            return Err(ToolError::Artifact("test artifact exceeds limit".into()));
        }
        let sha256: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let reference = BlobRef {
            sha256: sha256.clone(),
            byte_length: bytes.len() as u64,
            media_type: media_type.into(),
        };
        self.bytes.lock().unwrap().insert(sha256, bytes);
        Ok(reference)
    }

    fn open(&self, reference: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        let bytes = self
            .bytes
            .lock()
            .unwrap()
            .get(&reference.sha256)
            .cloned()
            .ok_or_else(|| ToolError::Artifact("missing test artifact".into()))?;
        let digest: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if bytes.len() as u64 != reference.byte_length || digest != reference.sha256 {
            return Err(ToolError::Artifact(
                "incorrect test artifact reference".into(),
            ));
        }
        Ok(Box::new(Cursor::new(bytes)))
    }
}

#[derive(Default)]
pub struct RecordingObserver {
    pub processes: Mutex<Vec<ProcessIdentity>>,
    pub fail: AtomicBool,
}

impl ProcessObserver for RecordingObserver {
    fn spawned(&self, process: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async move {
            self.processes.lock().unwrap().push(process);
            if self.fail.load(Ordering::SeqCst) {
                Err(ToolError::Uncertain("injected journal bind failure".into()))
            } else {
                Ok(())
            }
        })
    }
}

pub struct Fixture {
    pub root: tempfile::TempDir,
    pub context: ToolContext,
    pub tools: NativeTools,
    pub artifacts: Arc<MemoryArtifacts>,
    pub observer: Arc<RecordingObserver>,
}

impl Fixture {
    pub fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-tools-")
            .tempdir()
            .unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let artifacts = Arc::new(MemoryArtifacts::default());
        let observer = Arc::new(RecordingObserver::default());
        let context = ToolContext {
            cwd: fs::canonicalize(root.path()).unwrap(),
            shell: "/bin/bash".into(),
            exec_helper: env!("CARGO_BIN_EXE_quip-tools-exec-helper").into(),
            environment: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                ("HOME".into(), root.path().as_os_str().into()),
            ],
            limits: ToolLimits::default(),
            artifacts: artifacts.clone(),
            process_observer: observer.clone(),
            jobs: None,
        };
        Self {
            root,
            context,
            tools: NativeTools::new(),
            artifacts,
            observer,
        }
    }

    pub async fn call(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        self.tools
            .execute(name, arguments, &self.context, Cancellation::new())
            .await
    }
}

pub fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
