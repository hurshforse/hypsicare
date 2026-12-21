//! Shared fakes for the helper's integration tests.
#![allow(dead_code, unreachable_pub, clippy::unwrap_used)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

use hypsicare_helper::args::Allowed;
use hypsicare_helper::audit::AuditSink;
use hypsicare_helper::error::{HelperError, ProbeError};
use hypsicare_helper::exec::{ChildOutput, Executor};
use hypsicare_helper::plan::{CommandPlan, Tool, ToolLocator};
use hypsicare_helper::probe::{DevNum, DeviceProbe, NodeKind, NodeStat, SysScope};
use hypsicare_helper::{Outcome, Runtime, run};

/// A scripted /sys and /dev.
#[derive(Default)]
pub struct FakeProbe {
    pub sys: HashMap<(u8, String), DevNum>,
    pub nodes: HashMap<String, NodeStat>,
}

fn scope_key(s: SysScope) -> u8 {
    match s {
        SysScope::Block => 0,
        SysScope::NvmeController => 1,
    }
}

impl FakeProbe {
    pub fn add_block(&mut self, name: &str, major: u32, minor: u32) {
        let d = DevNum { major, minor };
        self.sys.insert((0, name.to_string()), d);
        self.nodes.insert(name.to_string(), NodeStat { kind: NodeKind::Block, rdev: d });
    }

    pub fn add_ctrl(&mut self, name: &str, minor: u32) {
        let d = DevNum { major: 241, minor };
        self.sys.insert((1, name.to_string()), d);
        self.nodes.insert(name.to_string(), NodeStat { kind: NodeKind::Char, rdev: d });
    }

    /// sda, sdb, nvme0n1, nvme0, vda, mmcblk0.
    pub fn typical() -> Self {
        let mut p = Self::default();
        p.add_block("sda", 8, 0);
        p.add_block("sdb", 8, 16);
        p.add_block("nvme0n1", 259, 0);
        p.add_block("vda", 254, 0);
        p.add_block("mmcblk0", 179, 0);
        p.add_ctrl("nvme0", 0);
        p
    }
}

impl DeviceProbe for FakeProbe {
    fn sysfs_devnum(&self, scope: SysScope, name: &str) -> Result<Option<DevNum>, ProbeError> {
        Ok(self.sys.get(&(scope_key(scope), name.to_string())).copied())
    }

    fn stat_node(&self, name: &str) -> Result<NodeStat, ProbeError> {
        self.nodes.get(name).copied().ok_or(ProbeError::NodeMissing)
    }
}

pub struct FakeTools(pub Vec<Tool>);

impl FakeTools {
    pub fn all() -> Self {
        Self(Tool::ALL.to_vec())
    }
}

impl ToolLocator for FakeTools {
    fn locate(&self, tool: Tool) -> Option<PathBuf> {
        self.0.contains(&tool).then(|| PathBuf::from(format!("/usr/bin/{}", tool.binary_name())))
    }
}

/// Records every plan; answers with a scripted result.
pub struct FakeExec {
    pub plans: RefCell<Vec<CommandPlan>>,
    pub result: RefCell<Result<ChildOutput, HelperError>>,
}

impl FakeExec {
    pub fn ok(stdout: &str) -> Self {
        Self::exit(0, stdout, "")
    }

    pub fn exit(code: i32, stdout: &str, stderr: &str) -> Self {
        Self {
            plans: RefCell::new(Vec::new()),
            result: RefCell::new(Ok(ChildOutput {
                exit_status: Some(code),
                signal: None,
                stdout: stdout.as_bytes().to_vec(),
                stderr: stderr.as_bytes().to_vec(),
            })),
        }
    }

    pub fn err(e: HelperError) -> Self {
        Self { plans: RefCell::new(Vec::new()), result: RefCell::new(Err(e)) }
    }

    pub fn calls(&self) -> usize {
        self.plans.borrow().len()
    }
}

impl Executor for FakeExec {
    fn run(&self, plan: &CommandPlan) -> Result<ChildOutput, HelperError> {
        self.plans.borrow_mut().push(plan.clone());
        self.result.borrow().clone()
    }
}

#[derive(Default)]
pub struct MemAudit(pub RefCell<Vec<String>>);

impl AuditSink for MemAudit {
    fn record(&self, line: &str) {
        self.0.borrow_mut().push(line.to_string());
    }
}

pub struct Harness {
    pub probe: FakeProbe,
    pub tools: FakeTools,
    pub exec: FakeExec,
    pub audit: MemAudit,
    pub euid: u32,
    pub allowed: Allowed,
}

impl Harness {
    pub fn new(exec: FakeExec) -> Self {
        Self {
            probe: FakeProbe::typical(),
            tools: FakeTools::all(),
            exec,
            audit: MemAudit::default(),
            euid: 0,
            allowed: Allowed::All,
        }
    }

    pub fn run(&self, args: &[&str]) -> Outcome {
        let rt = Runtime {
            euid: self.euid,
            allowed: self.allowed,
            invoking_uid: "1000".to_string(),
            probe: &self.probe,
            tools: &self.tools,
            exec: &self.exec,
            audit: &self.audit,
        };
        run(&rt, args)
    }
}

pub fn json(o: &Outcome) -> serde_json::Value {
    serde_json::from_str(&o.json).unwrap()
}
