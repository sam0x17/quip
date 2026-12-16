//! Fault points for Quip's failure tests.
//!
//! Production code marks a place where a test may stop, kill, slow or fail the
//! process. [`fault_point!`](crate::fault_point) can pause, exit or delay;
//! [`fault_io!`](crate::fault_io) can also return an injected I/O error;
//! [`hit_async`] and [`io_async`] can also hang an asynchronous task; and
//! [`param`] supplies a number. [`KNOWN_POINTS`] lists every point, and each
//! point accepts only the actions its call site can perform.
//!
//! Everything here is compiled in every build. Without the `fault-injection`
//! feature each function is an inline no-op that never reads the environment,
//! [`ENABLED`] is false, and [`reserved`] is always false. Product crates never
//! enable the feature. A crate whose tests inject faults enables it in its
//! development dependencies, which turns it on for every artifact of a test
//! build (including the `quip` binary that `quip-cli`'s integration tests run)
//! and for no artifact of an ordinary build. `quip --version` then ends in
//! ` (fault-injection)`.
//!
//! # Plans
//!
//! A [`FaultPlan`] reaches a process in one of two ways.
//!
//! - **Environment.** `QUIP_FAULTS` holds entries separated by `;`, each
//!   `role:point[/qualifier]=action[@hit][~scope]`, and `QUIP_FAULT_MARKERS`
//!   names the directory for pause markers. The `quip` binary reads both once,
//!   through [`init_from_env`], as the `daemon` role for the daemon and the
//!   `cli` role for every other command. Its hidden process gates never read
//!   them, entries for the other role are ignored, and environment snapshots
//!   never capture either variable ([`reserved`]).
//! - **In process.** [`FaultPlan::install`] adds entries to the running test
//!   process until the returned [`FaultGuard`] is dropped. Every entry needs a
//!   scope, so that tests running in parallel cannot trigger each other's
//!   faults. [`FaultPlan::install_exclusive`] also accepts unscoped entries; it
//!   holds a process-wide lock and belongs only in test targets whose tests all
//!   take it.
//!
//! Actions:
//!
//! - `pause` creates `<markers>/<point>.<pid>.reached` and parks the thread
//!   until the test kills the process;
//! - `exit[:code]` exits at once, with code [`DEFAULT_EXIT_CODE`] unless one is
//!   given, without running destructors. A code is 1 to 255, so the exit
//!   never looks like success;
//! - `error:ENOSPC|EIO|EDQUOT|EACCES` makes an I/O site return that error;
//! - `delay:<ms>` waits;
//! - `hang` creates the marker and never completes an asynchronous site;
//! - `param:<n>` supplies `n` to [`param`].
//!
//! The journal commit points take the command kind as their qualifier, the
//! settings write points the file name, and `setup.activate` and
//! `setup.restore` the step just completed, from a fixed list. The other
//! points take none. A plan entry whose qualifier the point's call sites never
//! pass is refused, and a call site that omits a needed qualifier, passes one
//! its point does not take or names an unknown step panics. An entry without a
//! qualifier matches every qualifier of its point. `@n` fires on the n-th
//! matching hit only, counting from 1; otherwise every matching hit fires.
//! Each entry counts its own matches. `~scope` restricts an entry to call sites
//! whose path lies under that absolute path, compared both as written and with
//! symbolic links resolved; a site path that climbs with `..` is compared only
//! once resolved.

use std::{
    ffi::{OsStr, OsString},
    fmt, io,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

/// Whether this build has the `fault-injection` feature.
pub const ENABLED: bool = cfg!(feature = "fault-injection");

/// The variable that holds an environment plan.
pub const FAULTS_VARIABLE: &str = "QUIP_FAULTS";

/// The variable that names the directory for pause and hang markers.
pub const MARKERS_VARIABLE: &str = "QUIP_FAULT_MARKERS";

/// The exit code of `exit` without an explicit code.
pub const DEFAULT_EXIT_CODE: i32 = 86;

/// The codes `exit` accepts. The system keeps only the low eight bits of an
/// exit code, so 256 would exit with 0 and -1 with 255, and 0 is success.
const EXIT_CODES: std::ops::RangeInclusive<i32> = 1..=255;

const EXIT_CODE_RANGE: &str = "the exit code must be a whole number from 1 to 255";

const PAUSE: u8 = 1;
const EXIT: u8 = 1 << 1;
const ERROR: u8 = 1 << 2;
const DELAY: u8 = 1 << 3;
const HANG: u8 = 1 << 4;
const PARAM: u8 = 1 << 5;

/// The qualifiers a point's call sites pass.
#[derive(Clone, Copy, Debug)]
enum Qualifiers {
    /// None: an entry with a qualifier would never fire.
    None,
    /// Always one, from an open set such as command kinds or file names.
    Any,
    /// Always one of these.
    OneOf(&'static [&'static str]),
}

/// The steps of setup activation after which `setup.activate` runs.
const ACTIVATE_STEPS: &[&str] = &[
    "saved",
    "stopped",
    "legacy_parked",
    "settings_applied",
    "installed",
    "started",
    "ready",
    "cutover_committed",
];

/// The steps of a setup restore after which `setup.restore` runs.
const RESTORE_STEPS: &[&str] = &[
    "marked",
    "stopped",
    "settings_restored",
    "legacy_restored",
    "install_restored",
    "started",
];

/// Every fault point: its name, the actions its call site can perform and the
/// qualifiers it passes.
#[rustfmt::skip]
const CATALOG: [(&str, u8, Qualifiers); 18] = {
    use Qualifiers::{Any, None, OneOf};
    [
        ("journal.commit.before", PAUSE | EXIT | ERROR | DELAY, Any),
        ("journal.commit.after", PAUSE | EXIT | ERROR | DELAY, Any),
        ("journal.max_page_count", PARAM, None),
        ("first_turn.prepare", DELAY, None),
        ("first_turn.resolve", ERROR, None),
        ("blob.write.data", ERROR | DELAY, None),
        ("blob.write.before_publish", PAUSE | EXIT | ERROR | DELAY, None),
        ("environment.save.before_rename", PAUSE | ERROR | DELAY, None),
        ("settings.write.before_rename", PAUSE | EXIT | ERROR | DELAY, Any),
        ("settings.write.after_rename", PAUSE | EXIT | ERROR | DELAY, Any),
        ("settings.vanished_grace_ms", PARAM, None),
        ("setup.activate", HANG | ERROR | DELAY, OneOf(ACTIVATE_STEPS)),
        ("setup.restore", HANG | ERROR | DELAY, OneOf(RESTORE_STEPS)),
        ("tool.dispatch.after_start", PAUSE | EXIT | DELAY, None),
        ("tool.settle.after_commit", PAUSE | EXIT | DELAY, None),
        ("compaction.after_checkpoint", PAUSE | EXIT | DELAY, None),
        ("workspace.integrate.after_bind", PAUSE | DELAY, None),
        ("workspace.integrate.before_confirm", PAUSE | DELAY, None),
    ]
};

const NAMES: [&str; CATALOG.len()] = {
    let mut names = [""; CATALOG.len()];
    let mut index = 0;
    while index < CATALOG.len() {
        names[index] = CATALOG[index].0;
        index += 1;
    }
    names
};

/// Every fault point. A plan or call site that names another point is
/// rejected.
pub const KNOWN_POINTS: &[&str] = &NAMES;

/// The actions each kind of call site performs.
#[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
enum Site {
    Hit,
    Io,
    HitAsync,
    IoAsync,
    Param,
}

#[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
impl Site {
    fn performs(self) -> u8 {
        match self {
            Self::Hit => PAUSE | EXIT | DELAY,
            Self::Io => PAUSE | EXIT | DELAY | ERROR,
            Self::HitAsync => PAUSE | EXIT | DELAY | HANG,
            Self::IoAsync => PAUSE | EXIT | DELAY | HANG | ERROR,
            Self::Param => PARAM,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Hit => "fault_point!",
            Self::Io => "fault_io!",
            Self::HitAsync => "hit_async",
            Self::IoAsync => "io_async",
            Self::Param => "param",
        }
    }
}

/// A fault point from the catalog.
#[derive(Clone, Copy, Debug)]
struct Point {
    name: &'static str,
    actions: u8,
    qualifiers: Qualifiers,
}

fn catalog(point: &str) -> Option<Point> {
    CATALOG
        .iter()
        .find(|(name, ..)| *name == point)
        .map(|&(name, actions, qualifiers)| Point {
            name,
            actions,
            qualifiers,
        })
}

/// The process role whose entries an environment plan applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// `quip daemon run` and the service's managed daemon.
    Daemon,
    /// Every other `quip` command.
    Cli,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Cli => "cli",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// An error number an `error` action can inject.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Errno {
    /// No space left on device.
    Enospc,
    /// Input/output error.
    Eio,
    /// Disk quota exceeded.
    Edquot,
    /// Permission denied.
    Eacces,
}

impl Errno {
    const ALL: [Self; 4] = [Self::Enospc, Self::Eio, Self::Edquot, Self::Eacces];

    /// The C name, as a plan writes it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Enospc => "ENOSPC",
            Self::Eio => "EIO",
            Self::Edquot => "EDQUOT",
            Self::Eacces => "EACCES",
        }
    }

    /// The error number on this platform.
    pub fn raw(self) -> i32 {
        match self {
            Self::Enospc => 28,
            Self::Eio => 5,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Self::Edquot => 122,
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            Self::Edquot => 69,
            Self::Eacces => 13,
        }
    }

    /// The operating-system error a failing call would return.
    pub fn to_io_error(self) -> io::Error {
        io::Error::from_raw_os_error(self.raw())
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|errno| errno.name() == name)
    }
}

/// What a fault point does when an entry fires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Create the marker and park the thread until the process is killed.
    Pause,
    /// Exit at once with this code, from 1 to 255, without running
    /// destructors.
    Exit(i32),
    /// Return this error from an I/O site.
    Error(Errno),
    /// Wait this long (whole milliseconds in an environment plan).
    Delay(Duration),
    /// Create the marker and never complete an asynchronous site.
    Hang,
    /// Supply this number to [`param`].
    Param(u64),
}

impl Action {
    fn bit(&self) -> u8 {
        match self {
            Self::Pause => PAUSE,
            Self::Exit(_) => EXIT,
            Self::Error(_) => ERROR,
            Self::Delay(_) => DELAY,
            Self::Hang => HANG,
            Self::Param(_) => PARAM,
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pause => formatter.write_str("pause"),
            Self::Exit(code) => write!(formatter, "exit:{code}"),
            Self::Error(errno) => write!(formatter, "error:{}", errno.name()),
            Self::Delay(duration) => write!(formatter, "delay:{}", duration.as_millis()),
            Self::Hang => formatter.write_str("hang"),
            Self::Param(value) => write!(formatter, "param:{value}"),
        }
    }
}

impl FromStr for Action {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (name, argument) = match text.split_once(':') {
            Some((name, argument)) => (name, Some(argument)),
            None => (text, None),
        };
        match (name, argument) {
            ("pause", None) => Ok(Self::Pause),
            ("hang", None) => Ok(Self::Hang),
            ("exit", None) => Ok(Self::Exit(DEFAULT_EXIT_CODE)),
            ("exit", Some(code)) => code
                .parse()
                .ok()
                .filter(|code| EXIT_CODES.contains(code))
                .map(Self::Exit)
                .ok_or(EXIT_CODE_RANGE),
            ("error", Some(name)) => Errno::from_name(name)
                .map(Self::Error)
                .ok_or("the error must be ENOSPC, EIO, EDQUOT or EACCES"),
            ("delay", Some(milliseconds)) => milliseconds
                .parse()
                .map(|milliseconds| Self::Delay(Duration::from_millis(milliseconds)))
                .map_err(|_| "the delay must be a whole number of milliseconds"),
            ("param", Some(value)) => value
                .parse()
                .map(Self::Param)
                .map_err(|_| "the parameter must be a non-negative integer"),
            _ => Err(
                "the action must be pause, exit[:code], error:<errno>, delay:<ms>, hang or param:<n>",
            ),
        }
    }
}

/// A plan that names an unknown point or an action its point cannot perform,
/// or that cannot be read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FaultError {
    /// The point is not in [`KNOWN_POINTS`].
    #[error("unknown fault point {point:?}; the known points are {}", KNOWN_POINTS.join(", "))]
    UnknownPoint { point: String },
    /// The point's call site cannot perform the action.
    #[error("fault point {point} cannot {action}")]
    Unsupported {
        point: &'static str,
        action: &'static str,
    },
    /// The point's call sites pass no qualifier, so the entry would never
    /// fire.
    #[error("fault point {point} takes no qualifier, so {point}/{qualifier} would never fire")]
    Unqualified {
        point: &'static str,
        qualifier: String,
    },
    /// The point's call sites never pass this qualifier.
    #[error(
        "fault point {point} has no qualifier {qualifier:?}; its qualifiers are {}",
        known.join(", ")
    )]
    UnknownQualifier {
        point: &'static str,
        qualifier: String,
        known: &'static [&'static str],
    },
    /// The entry does not follow `role:point[/qualifier]=action[@hit][~scope]`.
    #[error("invalid fault entry {entry:?}: {reason}")]
    Invalid { entry: String, reason: &'static str },
    /// `QUIP_FAULTS` is not UTF-8.
    #[error("the plan is not valid UTF-8")]
    NotUnicode,
}

/// One entry of a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fault {
    role: Option<Role>,
    point: &'static str,
    qualifier: Option<String>,
    action: Action,
    hit: Option<u32>,
    scope: Option<PathBuf>,
}

impl Fault {
    fn new(role: Option<Role>, target: &str, action: Action) -> Result<Self, FaultError> {
        let (point, qualifier) = match target.split_once('/') {
            Some((point, qualifier)) => (point, Some(qualifier)),
            None => (target, None),
        };
        let Some(known) = catalog(point) else {
            return Err(FaultError::UnknownPoint {
                point: point.to_owned(),
            });
        };
        if known.actions & action.bit() == 0 {
            return Err(FaultError::Unsupported {
                point: known.name,
                action: action_name(&action),
            });
        }
        let invalid = |reason| FaultError::Invalid {
            entry: target.to_owned(),
            reason,
        };
        if let Action::Exit(code) = action
            && !EXIT_CODES.contains(&code)
        {
            return Err(invalid(EXIT_CODE_RANGE));
        }
        if let Some(qualifier) = qualifier {
            if qualifier.is_empty() || qualifier.contains([';', '=']) {
                return Err(invalid(
                    "a qualifier must be non-empty and contain no ';' or '='",
                ));
            }
            match known.qualifiers {
                Qualifiers::None => {
                    return Err(FaultError::Unqualified {
                        point: known.name,
                        qualifier: qualifier.to_owned(),
                    });
                }
                Qualifiers::OneOf(steps) if !steps.contains(&qualifier) => {
                    return Err(FaultError::UnknownQualifier {
                        point: known.name,
                        qualifier: qualifier.to_owned(),
                        known: steps,
                    });
                }
                Qualifiers::Any | Qualifiers::OneOf(_) => {}
            }
        }
        Ok(Self {
            role,
            point: known.name,
            qualifier: qualifier.map(str::to_owned),
            action,
            hit: None,
            scope: None,
        })
    }

    fn parse(entry: &str) -> Result<Self, FaultError> {
        let invalid = |reason| FaultError::Invalid {
            entry: entry.to_owned(),
            reason,
        };
        let (role, rest) = entry
            .split_once(':')
            .ok_or_else(|| invalid("expected role:point=action"))?;
        let role = match role {
            "daemon" => Role::Daemon,
            "cli" => Role::Cli,
            _ => return Err(invalid("the role must be daemon or cli")),
        };
        let (target, specification) = rest
            .split_once('=')
            .ok_or_else(|| invalid("expected role:point=action"))?;
        let (specification, scope) = match specification.split_once('~') {
            Some((specification, scope)) => (specification, Some(scope)),
            None => (specification, None),
        };
        let (action, hit) = match specification.split_once('@') {
            Some((action, hit)) => (action, Some(hit)),
            None => (specification, None),
        };
        let action = action.parse().map_err(invalid)?;
        let mut fault = Self::new(Some(role), target, action).map_err(|error| match error {
            FaultError::Invalid { reason, .. } => invalid(reason),
            error => error,
        })?;
        if let Some(hit) = hit {
            fault.hit = Some(
                parse_hit(hit)
                    .ok_or_else(|| invalid("the hit must be a whole number of at least 1"))?,
            );
        }
        if let Some(scope) = scope {
            fault.scope = Some(
                parse_scope(scope).ok_or_else(|| invalid("the scope must be an absolute path"))?,
            );
        }
        Ok(fault)
    }

    fn render(&self) -> String {
        let role = self
            .role
            .expect("an environment plan gives every entry a role: use daemon() or cli()");
        let mut text = format!("{role}:{}", self.point);
        if let Some(qualifier) = &self.qualifier {
            text.push('/');
            text.push_str(qualifier);
        }
        text.push('=');
        text.push_str(&self.action.to_string());
        if let Some(hit) = self.hit {
            text.push_str(&format!("@{hit}"));
        }
        if let Some(scope) = &self.scope {
            // Parsing trims each entry, so a trailing space would be lost.
            let scope = scope
                .to_str()
                .filter(|scope| !scope.contains(';') && scope.trim_end() == *scope)
                .unwrap_or_else(|| {
                    panic!("scope {scope:?} must be UTF-8 without ';' or trailing whitespace")
                });
            text.push('~');
            text.push_str(scope);
        }
        text
    }
}

fn action_name(action: &Action) -> &'static str {
    match action {
        Action::Pause => "pause",
        Action::Exit(_) => "exit",
        Action::Error(_) => "fail with an error",
        Action::Delay(_) => "delay",
        Action::Hang => "hang",
        Action::Param(_) => "supply a parameter",
    }
}

fn parse_hit(text: &str) -> Option<u32> {
    text.parse().ok().filter(|hit| *hit > 0)
}

fn parse_scope(text: &str) -> Option<PathBuf> {
    Some(PathBuf::from(text)).filter(|scope| scope.is_absolute())
}

/// A set of fault entries for a process, built in code or parsed from
/// `QUIP_FAULTS`.
///
/// Builder methods panic on an unknown point or an action the point cannot
/// perform, so a misspelled plan fails its test at once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct FaultPlan {
    faults: Vec<Fault>,
    markers: Option<PathBuf>,
}

impl FaultPlan {
    /// An empty plan.
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses entries in the `QUIP_FAULTS` syntax. Empty entries are ignored.
    pub fn parse(text: &str) -> Result<Self, FaultError> {
        let faults = text
            .split(';')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(Fault::parse)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            faults,
            markers: None,
        })
    }

    /// Sets the directory where `pause` and `hang` create their markers.
    pub fn markers(mut self, directory: impl Into<PathBuf>) -> Self {
        self.markers = Some(directory.into());
        self
    }

    /// Adds an entry without a role, for a plan installed in this process.
    /// `target` is `point` or `point/qualifier`.
    pub fn at(self, target: &str, action: Action) -> Self {
        self.push(None, target, action)
    }

    /// Adds an entry for the daemon role.
    pub fn daemon(self, target: &str, action: Action) -> Self {
        self.push(Some(Role::Daemon), target, action)
    }

    /// Adds an entry for the CLI role.
    pub fn cli(self, target: &str, action: Action) -> Self {
        self.push(Some(Role::Cli), target, action)
    }

    fn push(mut self, role: Option<Role>, target: &str, action: Action) -> Self {
        let fault = Fault::new(role, target, action).unwrap_or_else(|error| panic!("{error}"));
        self.faults.push(fault);
        self
    }

    fn last(&mut self) -> &mut Fault {
        self.faults
            .last_mut()
            .expect("add an entry before qualifying it")
    }

    /// Makes the last entry fire on its `hit`-th match only, counting from 1.
    pub fn on_hit(mut self, hit: u32) -> Self {
        assert!(hit > 0, "hits count from 1");
        self.last().hit = Some(hit);
        self
    }

    /// Restricts the last entry to call sites under `prefix`, an absolute path.
    pub fn scoped(mut self, prefix: impl Into<PathBuf>) -> Self {
        let prefix = prefix.into();
        assert!(prefix.is_absolute(), "scope {prefix:?} must be absolute");
        self.last().scope = Some(prefix);
        self
    }

    /// The `QUIP_FAULTS` and, when markers are set, `QUIP_FAULT_MARKERS`
    /// variables that pass this plan to a `quip` process.
    ///
    /// # Panics
    ///
    /// Panics without the `fault-injection` feature, for an entry without a
    /// role, and for a scope that the variable cannot carry: one that is not
    /// UTF-8, contains `;` or ends in whitespace.
    pub fn to_env(&self) -> Vec<(OsString, OsString)> {
        require_enabled();
        let faults = self
            .faults
            .iter()
            .map(Fault::render)
            .collect::<Vec<_>>()
            .join(";");
        let mut variables = vec![(FAULTS_VARIABLE.into(), faults.into())];
        if let Some(markers) = &self.markers {
            variables.push((MARKERS_VARIABLE.into(), markers.clone().into_os_string()));
        }
        variables
    }

    /// Installs the plan in this process until the guard is dropped.
    ///
    /// # Panics
    ///
    /// Panics without the `fault-injection` feature, and for an entry without
    /// a scope: an unscoped entry would fire in tests running in parallel.
    pub fn install(self) -> FaultGuard {
        require_enabled();
        if let Some(fault) = self.faults.iter().find(|fault| fault.scope.is_none()) {
            panic!(
                "in-process fault {} has no scope; scope it with FaultPlan::scoped or use \
                 install_exclusive in a target whose tests all take the exclusive lock",
                fault.point
            );
        }
        self.register(false)
    }

    /// Installs the plan, which may contain unscoped entries, while holding a
    /// process-wide lock that other exclusive plans wait for. Use it only in
    /// test targets whose fault tests all take this lock.
    ///
    /// # Panics
    ///
    /// Panics without the `fault-injection` feature.
    pub fn install_exclusive(self) -> FaultGuard {
        require_enabled();
        self.register(true)
    }

    #[cfg(feature = "fault-injection")]
    fn register(self, exclusive: bool) -> FaultGuard {
        active::register(self, exclusive)
    }

    #[cfg(not(feature = "fault-injection"))]
    fn register(self, _exclusive: bool) -> FaultGuard {
        unreachable!("require_enabled panics first")
    }
}

#[track_caller]
fn require_enabled() {
    if !ENABLED {
        panic!("enable quip-types/fault-injection in this crate's dev-dependencies");
    }
}

/// Keeps an installed plan active; dropping it removes the plan's entries.
#[derive(Debug)]
#[must_use = "dropping the guard removes the plan"]
pub struct FaultGuard {
    #[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
    owner: u64,
    #[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
    exclusive: bool,
}

impl FaultGuard {
    /// How many times this plan's entries for `point` have matched a call
    /// site, whether or not they fired.
    pub fn hits(&self, point: &str) -> u32 {
        #[cfg(feature = "fault-injection")]
        {
            active::hits(self.owner, point)
        }
        #[cfg(not(feature = "fault-injection"))]
        {
            let _ = point;
            0
        }
    }
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        #[cfg(feature = "fault-injection")]
        active::unregister(self.owner, self.exclusive);
    }
}

/// Reads `QUIP_FAULTS` and `QUIP_FAULT_MARKERS` once and keeps the entries for
/// `role`. Later calls do nothing. Without the feature it reads nothing.
///
/// Every entry is checked, whatever its role, so a misspelled plan fails the
/// process that reads it. The error describes the plan without naming the
/// variable; `quip` reports it as `quip: QUIP_FAULTS: <error>`.
pub fn init_from_env(role: Role) -> Result<(), FaultError> {
    #[cfg(feature = "fault-injection")]
    {
        active::init(role)
    }
    #[cfg(not(feature = "fault-injection"))]
    {
        let _ = role;
        Ok(())
    }
}

/// Whether `name` is one of the variables that carry a plan. Environment
/// snapshots drop them, so a plan never reaches a tool, server or extension.
/// Always false without the feature.
#[inline(always)]
pub fn reserved(name: &OsStr) -> bool {
    ENABLED && (name == OsStr::new(FAULTS_VARIABLE) || name == OsStr::new(MARKERS_VARIABLE))
}

/// A synchronous fault point that can pause, exit or delay. Prefer
/// [`fault_point!`](crate::fault_point).
#[cfg_attr(not(feature = "fault-injection"), inline(always))]
pub fn hit(point: &str, qualifier: Option<&str>, scope: Option<&Path>) {
    #[cfg(feature = "fault-injection")]
    for firing in active::firing(Site::Hit, point, qualifier, scope) {
        firing.perform();
    }
    #[cfg(not(feature = "fault-injection"))]
    let _ = (point, qualifier, scope);
}

/// A synchronous fault point that can also fail with an injected I/O error.
/// Prefer [`fault_io!`](crate::fault_io).
#[cfg_attr(not(feature = "fault-injection"), inline(always))]
pub fn io(point: &str, qualifier: Option<&str>, scope: Option<&Path>) -> Option<io::Error> {
    #[cfg(feature = "fault-injection")]
    {
        let mut error = None;
        for firing in active::firing(Site::Io, point, qualifier, scope) {
            if let Some(injected) = firing.perform() {
                error.get_or_insert(injected);
            }
        }
        error
    }
    #[cfg(not(feature = "fault-injection"))]
    {
        let _ = (point, qualifier, scope);
        None
    }
}

/// A number supplied by the plan, such as a page limit.
#[cfg_attr(not(feature = "fault-injection"), inline(always))]
pub fn param(point: &str, scope: Option<&Path>) -> Option<u64> {
    #[cfg(feature = "fault-injection")]
    {
        active::firing(Site::Param, point, None, scope)
            .into_iter()
            .find_map(|firing| match firing.action {
                Action::Param(value) => Some(value),
                _ => None,
            })
    }
    #[cfg(not(feature = "fault-injection"))]
    {
        let _ = (point, scope);
        None
    }
}

/// An asynchronous fault point that can pause, exit, delay or hang.
pub async fn hit_async(point: &str, qualifier: Option<&str>, scope: Option<&Path>) {
    #[cfg(feature = "fault-injection")]
    for firing in active::firing(Site::HitAsync, point, qualifier, scope) {
        firing.perform_async().await;
    }
    #[cfg(not(feature = "fault-injection"))]
    let _ = (point, qualifier, scope);
}

/// An asynchronous fault point that can also fail with an injected I/O error.
pub async fn io_async(
    point: &str,
    qualifier: Option<&str>,
    scope: Option<&Path>,
) -> Option<io::Error> {
    #[cfg(feature = "fault-injection")]
    {
        let mut error = None;
        for firing in active::firing(Site::IoAsync, point, qualifier, scope) {
            if let Some(injected) = firing.perform_async().await {
                error.get_or_insert(injected);
            }
        }
        error
    }
    #[cfg(not(feature = "fault-injection"))]
    {
        let _ = (point, qualifier, scope);
        None
    }
}

/// Marks a synchronous fault point that can pause, exit or delay.
///
/// `fault_point!("point")`, `fault_point!("point", qualifier)`,
/// `fault_point!("point", scope = path)` or
/// `fault_point!("point", qualifier, scope = path)`. The qualifier is anything
/// that borrows as `str`, and the scope anything that borrows as `Path`.
#[macro_export]
macro_rules! fault_point {
    ($point:literal) => {
        $crate::fault::hit(
            $point,
            ::core::option::Option::None,
            ::core::option::Option::None,
        )
    };
    ($point:literal, scope = $scope:expr) => {
        $crate::fault::hit(
            $point,
            ::core::option::Option::None,
            ::core::option::Option::Some(::core::convert::AsRef::<::std::path::Path>::as_ref(
                $scope,
            )),
        )
    };
    ($point:literal, $qualifier:expr) => {
        $crate::fault::hit(
            $point,
            ::core::option::Option::Some(::core::convert::AsRef::<str>::as_ref(&$qualifier)),
            ::core::option::Option::None,
        )
    };
    ($point:literal, $qualifier:expr, scope = $scope:expr) => {
        $crate::fault::hit(
            $point,
            ::core::option::Option::Some(::core::convert::AsRef::<str>::as_ref(&$qualifier)),
            ::core::option::Option::Some(::core::convert::AsRef::<::std::path::Path>::as_ref(
                $scope,
            )),
        )
    };
}

/// Marks a synchronous fault point that can also fail: when the plan injects
/// an error, the enclosing function returns `Err(error.into())`.
///
/// Takes the same forms as [`fault_point!`](crate::fault_point).
#[macro_export]
macro_rules! fault_io {
    ($point:literal) => {
        $crate::fault_io!(@check $crate::fault::io(
            $point,
            ::core::option::Option::None,
            ::core::option::Option::None,
        ))
    };
    ($point:literal, scope = $scope:expr) => {
        $crate::fault_io!(@check $crate::fault::io(
            $point,
            ::core::option::Option::None,
            ::core::option::Option::Some(::core::convert::AsRef::<::std::path::Path>::as_ref(
                $scope,
            )),
        ))
    };
    ($point:literal, $qualifier:expr) => {
        $crate::fault_io!(@check $crate::fault::io(
            $point,
            ::core::option::Option::Some(::core::convert::AsRef::<str>::as_ref(&$qualifier)),
            ::core::option::Option::None,
        ))
    };
    ($point:literal, $qualifier:expr, scope = $scope:expr) => {
        $crate::fault_io!(@check $crate::fault::io(
            $point,
            ::core::option::Option::Some(::core::convert::AsRef::<str>::as_ref(&$qualifier)),
            ::core::option::Option::Some(::core::convert::AsRef::<::std::path::Path>::as_ref(
                $scope,
            )),
        ))
    };
    (@check $call:expr) => {
        if let ::core::option::Option::Some(error) = $call {
            return ::core::result::Result::Err(::core::convert::From::from(error));
        }
    };
}

#[cfg(feature = "fault-injection")]
mod active {
    //! The live plans of a test build.

    use super::{
        Action, FAULTS_VARIABLE, Fault, FaultError, FaultGuard, FaultPlan, MARKERS_VARIABLE,
        Qualifiers, Role, Site,
    };
    use std::{
        env,
        fs::{self, OpenOptions},
        future::Future,
        io,
        path::{Component, Path, PathBuf},
        sync::{
            Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
            atomic::{AtomicU32, AtomicU64, Ordering},
        },
        task::{Poll, Waker},
        time::Duration,
    };

    /// An entry with its match counter.
    struct Live {
        fault: Fault,
        markers: Option<PathBuf>,
        owner: u64,
        canonical_scope: Option<PathBuf>,
        hits: AtomicU32,
    }

    impl Live {
        fn new(fault: Fault, markers: Option<PathBuf>, owner: u64) -> Self {
            let canonical_scope = fault.scope.as_deref().and_then(resolve);
            Self {
                fault,
                markers,
                owner,
                canonical_scope,
                hits: AtomicU32::new(0),
            }
        }

        fn matches(&self, point: &str, qualifier: Option<&str>, scope: Option<&Path>) -> bool {
            self.fault.point == point
                && self
                    .fault
                    .qualifier
                    .as_deref()
                    .is_none_or(|expected| Some(expected) == qualifier)
                && self.within(scope)
        }

        fn within(&self, site: Option<&Path>) -> bool {
            let Some(prefix) = &self.fault.scope else {
                return true;
            };
            let Some(site) = site else {
                return false;
            };
            let under = |path: &Path| {
                path.starts_with(prefix)
                    || self
                        .canonical_scope
                        .as_ref()
                        .is_some_and(|canonical| path.starts_with(canonical))
            };
            // A site path that climbs with `..` can leave the scope while it
            // still starts with it as written, so only its resolved form
            // counts. Otherwise the site may reach the scope through a symbolic
            // link, such as macOS's /tmp, or name a file that does not exist
            // yet.
            let climbs = site
                .components()
                .any(|component| component == Component::ParentDir);
            (!climbs && under(site)) || resolve(site).is_some_and(|resolved| under(&resolved))
        }
    }

    /// `path` with symbolic links resolved through its nearest existing
    /// ancestor, followed by the components that do not exist yet, with each
    /// `..` among those removing the component before it. Nothing in that
    /// tail exists, so none of it can be a link that `..` would leave.
    fn resolve(path: &Path) -> Option<PathBuf> {
        let mut existing = path;
        let mut missing = Vec::new();
        loop {
            if let Ok(canonical) = fs::canonicalize(existing) {
                let mut resolved = canonical;
                for part in missing.into_iter().rev() {
                    match part {
                        Component::ParentDir => {
                            resolved.pop();
                        }
                        part => resolved.push(part),
                    }
                }
                return Some(resolved);
            }
            missing.push(existing.components().next_back()?);
            existing = existing.parent()?;
        }
    }

    static ENVIRONMENT: OnceLock<Vec<Arc<Live>>> = OnceLock::new();
    static INSTALLED: Mutex<Vec<Arc<Live>>> = Mutex::new(Vec::new());
    static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
    static EXCLUSIVE: Mutex<bool> = Mutex::new(false);
    static RELEASED: Condvar = Condvar::new();

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn init(role: Role) -> Result<(), FaultError> {
        if ENVIRONMENT.get().is_some() {
            return Ok(());
        }
        let plan = match env::var_os(FAULTS_VARIABLE) {
            None => FaultPlan::new(),
            Some(text) => FaultPlan::parse(text.to_str().ok_or(FaultError::NotUnicode)?)?,
        };
        let markers = env::var_os(MARKERS_VARIABLE).map(PathBuf::from);
        let entries = plan
            .faults
            .into_iter()
            .filter(|fault| fault.role == Some(role))
            .map(|fault| Arc::new(Live::new(fault, markers.clone(), 0)))
            .collect();
        let _ = ENVIRONMENT.set(entries);
        Ok(())
    }

    pub(super) fn register(plan: FaultPlan, exclusive: bool) -> FaultGuard {
        if exclusive {
            let mut held = lock(&EXCLUSIVE);
            while *held {
                held = RELEASED.wait(held).unwrap_or_else(PoisonError::into_inner);
            }
            *held = true;
        }
        let owner = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
        let markers = plan.markers;
        lock(&INSTALLED).extend(
            plan.faults
                .into_iter()
                .map(|fault| Arc::new(Live::new(fault, markers.clone(), owner))),
        );
        FaultGuard { owner, exclusive }
    }

    pub(super) fn unregister(owner: u64, exclusive: bool) {
        lock(&INSTALLED).retain(|live| live.owner != owner);
        if exclusive {
            *lock(&EXCLUSIVE) = false;
            RELEASED.notify_all();
        }
    }

    pub(super) fn hits(owner: u64, point: &str) -> u32 {
        lock(&INSTALLED)
            .iter()
            .filter(|live| live.owner == owner && live.fault.point == point)
            .map(|live| live.hits.load(Ordering::SeqCst))
            .sum()
    }

    /// One entry that fired at a call site.
    pub(super) struct Firing {
        pub(super) action: Action,
        point: &'static str,
        markers: Option<PathBuf>,
    }

    /// The entries that fire at this call site, in plan order (environment
    /// entries first). Panics if the site names an unknown point, or calls a
    /// function that cannot perform every action its point accepts.
    pub(super) fn firing(
        site: Site,
        point: &str,
        qualifier: Option<&str>,
        scope: Option<&Path>,
    ) -> Vec<Firing> {
        let Some(known) = super::catalog(point) else {
            panic!("fault site names unknown point {point:?}");
        };
        let point = known.name;
        assert!(
            known.actions & !site.performs() == 0,
            "fault point {point} accepts actions that {} cannot perform",
            site.name()
        );
        match (known.qualifiers, qualifier) {
            (Qualifiers::None, None) => {}
            (Qualifiers::None, Some(qualifier)) => {
                panic!(
                    "fault point {point} takes no qualifier, but a call site passed {qualifier:?}"
                )
            }
            (_, None | Some("")) => {
                panic!("fault point {point} needs a non-empty qualifier at every call site")
            }
            (Qualifiers::Any, Some(_)) => {}
            (Qualifiers::OneOf(steps), Some(qualifier)) => assert!(
                steps.contains(&qualifier),
                "fault point {point} has no qualifier {qualifier:?}; its qualifiers are {}",
                steps.join(", ")
            ),
        }
        let environment = ENVIRONMENT.get().map(Vec::as_slice).unwrap_or_default();
        let installed = lock(&INSTALLED).clone();
        if environment.is_empty() && installed.is_empty() {
            return Vec::new();
        }
        environment
            .iter()
            .chain(&installed)
            .filter(|live| live.matches(point, qualifier, scope))
            .filter_map(|live| {
                let hit = live.hits.fetch_add(1, Ordering::SeqCst) + 1;
                live.fault
                    .hit
                    .is_none_or(|expected| expected == hit)
                    .then(|| Firing {
                        action: live.fault.action.clone(),
                        point,
                        markers: live.markers.clone(),
                    })
            })
            .collect()
    }

    impl Firing {
        /// Performs a synchronous action; returns the injected error, if any.
        pub(super) fn perform(self) -> Option<io::Error> {
            match self.action {
                Action::Pause => self.pause(),
                Action::Exit(code) => std::process::exit(code),
                Action::Error(errno) => return Some(errno.to_io_error()),
                Action::Delay(duration) => std::thread::sleep(duration),
                Action::Hang | Action::Param(_) => {
                    unreachable!("the site check rejects actions a site cannot perform")
                }
            }
            None
        }

        /// Performs an asynchronous action; returns the injected error, if any.
        pub(super) async fn perform_async(self) -> Option<io::Error> {
            match self.action {
                Action::Hang => {
                    self.mark();
                    std::future::pending::<()>().await;
                    None
                }
                Action::Delay(duration) => {
                    sleep(duration).await;
                    None
                }
                _ => self.perform(),
            }
        }

        fn pause(&self) -> ! {
            self.mark();
            loop {
                std::thread::park();
            }
        }

        /// Creates `<markers>/<point>.<pid>.reached`, if markers are set.
        fn mark(&self) {
            let Some(markers) = &self.markers else {
                return;
            };
            let path = markers.join(format!("{}.{}.reached", self.point, std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("cannot create fault marker {path:?}: {error}"),
            }
        }
    }

    /// Waits without a runtime: a thread wakes the task when time is up.
    fn sleep(duration: Duration) -> impl Future<Output = ()> {
        let state = Arc::new(Mutex::new((false, None::<Waker>)));
        let mut started = false;
        std::future::poll_fn(move |context| {
            let mut guard = lock(&state);
            if guard.0 {
                return Poll::Ready(());
            }
            guard.1 = Some(context.waker().clone());
            if !started {
                started = true;
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    std::thread::sleep(duration);
                    let mut guard = lock(&state);
                    guard.0 = true;
                    if let Some(waker) = guard.1.take() {
                        waker.wake();
                    }
                });
            }
            Poll::Pending
        })
    }
}
