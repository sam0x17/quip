//! A single process observation for daemon restart tests.

use quip_tools::process::ProcessInspector;
use quip_types::ProcessIdentity;
use std::{io, sync::Mutex};

/// Supplies an identity without consulting the machine running the test.
pub struct ScriptedInspector {
    current: ProcessIdentity,
    inspected: Mutex<Vec<u32>>,
}

impl ScriptedInspector {
    pub fn new(current: ProcessIdentity) -> Self {
        Self {
            current,
            inspected: Mutex::default(),
        }
    }

    pub fn inspected(&self) -> Vec<u32> {
        self.inspected.lock().unwrap().clone()
    }
}

impl ProcessInspector for ScriptedInspector {
    fn identity(&self, pid: u32) -> io::Result<Option<ProcessIdentity>> {
        self.inspected.lock().unwrap().push(pid);
        Ok((pid == self.current.pid).then(|| self.current.clone()))
    }

    fn boot_identity(&self) -> io::Result<String> {
        Ok(self.current.boot_identity.clone())
    }
}
