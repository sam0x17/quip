//! Rewrites the upstream spellings that clap cannot read into ones it can, before
//! parsing. The upstream multi-character short flags become their long flags, since
//! clap would read `-nt` as `-n t`, and `--list-models SEARCH` becomes
//! `--list-models=SEARCH`, since clap cannot make an option's value optional
//! and still take it from the next argument.
//!
//! Only the chat's own arguments are rewritten: those before the first
//! subcommand and after `resume`, `continue` or `rpc`. Nothing after `--` and no flag
//! value changes, and how many values a flag takes comes from the clap
//! definition itself. A chat argument clap would misread, such as `-ntt`,
//! which it reads as `-n tt`, is marked to be refused as typed instead.
//!
//! [`read_leniently`] reads a command line clap refused once more without
//! each option it refused, so that a chat command line can report them all
//! in the reference CLI's words along with its other flags' diagnostics.

use clap::{
    Arg, ArgMatches, Command,
    error::{ContextKind, ContextValue, ErrorKind},
};
use std::{
    ffi::{OsStr, OsString},
    ops::Range,
};

/// The upstream multi-character short flags and the long flags they stand for. Each
/// is rewritten only when its long flag exists, so the table can name flags
/// that Quip does not define yet.
const MULTI_CHAR_SHORT_FLAGS: [(&str, &str); 8] = [
    ("-nt", "no-tools"),
    ("-nbt", "no-builtin-tools"),
    ("-xt", "exclude-tools"),
    ("-ne", "no-extensions"),
    ("-ns", "no-skills"),
    ("-np", "no-prompt-templates"),
    ("-nc", "no-context-files"),
    ("-na", "no-approve"),
];

/// The subcommands that take the chat flags, whose arguments are rewritten
/// like the top-level ones.
const CHAT_SUBCOMMANDS: [&str; 3] = ["resume", "continue", "rpc"];

const LIST_MODELS: &str = "list-models";

/// The most options clap may refuse on one command line before
/// [`read_leniently`] gives up and clap's own error stands. Finding each
/// one takes several more parses of the line.
const MOST_REFUSED: usize = 64;

/// A command line in the form clap parses, with what [`normalize`] changed
/// in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    /// The arguments, the program name first.
    pub args: Vec<OsString>,
    /// The index in `args` of each multi-character short flag rewritten as
    /// its long flag, with the flag as typed.
    typed: Vec<(usize, OsString)>,
    /// The indices in `args` of the arguments to refuse as unknown options,
    /// in order.
    unknown: Vec<usize>,
    /// Where the resume or continue subcommand starts. Neither takes a
    /// free-form prompt after an unknown flag.
    resume_or_continue: Option<usize>,
}

impl Line {
    /// The options refused before clap reads the line, in command-line
    /// order: each short flag that begins like one of the multi-character
    /// short flags and has its value attached, such as `-ntt`, `-n=x` or
    /// the `-pnt` of a cluster. Clap would read the rest of it as the value,
    /// so a mistyped `-nt` would name the chat and leave its tools on, while
    /// the reference CLI refuses it as typed.
    pub fn refused(&self) -> Vec<Refused> {
        self.unknown
            .iter()
            .map(|&index| Refused::Unknown(self.args[index].to_string_lossy().into_owned()))
            .collect()
    }

    /// The argument at `index` in `args` as typed.
    fn typed(&self, index: usize) -> &OsStr {
        self.typed
            .iter()
            .find(|(rewritten, _)| *rewritten == index)
            .map_or(self.args[index].as_os_str(), |(_, typed)| typed)
    }
}

/// Returns `args`, the program name first, in the form `command` parses,
/// with the arguments to refuse before clap reads them.
pub fn normalize(args: impl IntoIterator<Item = OsString>, mut command: Command) -> Line {
    command.build();
    let mut args = args.into_iter().peekable();
    let mut normalized: Vec<OsString> = args.next().into_iter().collect();
    let mut typed = Vec::new();
    let mut unknown = Vec::new();
    let mut scope = &command;
    let mut resume_or_continue = None;
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            normalized.push(arg);
            continue;
        };
        if text == "--" {
            normalized.push(arg);
            normalized.extend(args);
            break;
        }
        if let Some(long) = text.strip_prefix("--") {
            let (name, attached) = match long.split_once('=') {
                Some((name, _)) => (name, true),
                None => (long, false),
            };
            match find_long(scope, name) {
                Some(_) if name == LIST_MODELS && !attached => {
                    // The upstream rule: the next argument is the search unless it
                    // looks like a flag or a file attachment.
                    match args.next_if(|next| is_search(next)) {
                        Some(search) => {
                            let mut joined = OsString::from("--list-models=");
                            joined.push(search);
                            normalized.push(joined);
                        }
                        None => normalized.push(arg),
                    }
                }
                Some(flag) if !attached => {
                    normalized.push(arg);
                    skip_values(scope, flag, &mut args, &mut normalized);
                }
                _ => normalized.push(arg),
            }
            continue;
        }
        if text.len() > 1 && text.starts_with('-') {
            if let Some(flag) = MULTI_CHAR_SHORT_FLAGS
                .iter()
                .find(|(short, _)| *short == text)
                .and_then(|(_, long)| find_long(scope, long))
            {
                typed.push((normalized.len(), arg.clone()));
                normalized.push(format!("--{}", flag.get_long().unwrap_or_default()).into());
                skip_values(scope, flag, &mut args, &mut normalized);
                continue;
            }
            normalized.push(arg.clone());
            // A cluster such as `-pq` ends at its first flag with a value,
            // which is the rest of the cluster or the next argument.
            for (index, short) in text.char_indices().skip(1) {
                let Some(flag) = find_short(scope, short) else {
                    break;
                };
                if takes_values(flag) {
                    if index + short.len_utf8() == text.len() {
                        skip_values(scope, flag, &mut args, &mut normalized);
                    } else if begins_multi_character_short(short) {
                        unknown.push(normalized.len() - 1);
                    }
                    break;
                }
            }
            continue;
        }
        normalized.push(arg.clone());
        if let Some(subcommand) = scope.find_subcommand(text) {
            if !CHAT_SUBCOMMANDS.contains(&subcommand.get_name()) {
                normalized.extend(args);
                break;
            }
            if matches!(subcommand.get_name(), "resume" | "continue") {
                resume_or_continue = Some(normalized.len() - 1);
            }
            scope = subcommand;
        }
    }
    Line {
        args: normalized,
        typed,
        unknown,
        resume_or_continue,
    }
}

/// Whether `short` is the first letter of a multi-character short flag, as
/// the `n` of `-nt` is.
fn begins_multi_character_short(short: char) -> bool {
    MULTI_CHAR_SHORT_FLAGS
        .iter()
        .any(|(flag, _)| flag[1..].starts_with(short))
}

fn is_search(arg: &OsStr) -> bool {
    let bytes = arg.as_encoded_bytes();
    !bytes.starts_with(b"-") && !bytes.starts_with(b"@")
}

fn find_long<'c>(scope: &'c Command, name: &str) -> Option<&'c Arg> {
    scope.get_arguments().find(|flag| {
        flag.get_long() == Some(name)
            || flag
                .get_all_aliases()
                .is_some_and(|aliases| aliases.contains(&name))
    })
}

fn find_short(scope: &Command, short: char) -> Option<&Arg> {
    scope.get_arguments().find(|flag| {
        flag.get_short() == Some(short)
            || flag
                .get_all_short_aliases()
                .is_some_and(|aliases| aliases.contains(&short))
    })
}

/// Whether the flag takes its value from the next argument. A flag that
/// requires `=` takes none from there.
fn takes_values(flag: &Arg) -> bool {
    flag.get_num_args()
        .is_some_and(|range| range.takes_values())
        && !flag.is_require_equals_set()
}

/// Copies the values `flag` takes from the arguments that follow it, as
/// clap reads them: up to its maximum, stopping at an argument that looks
/// like a flag unless the flag accepts those.
fn skip_values(
    scope: &Command,
    flag: &Arg,
    args: &mut std::iter::Peekable<impl Iterator<Item = OsString>>,
    normalized: &mut Vec<OsString>,
) {
    if !takes_values(flag) {
        return;
    }
    // With subcommand precedence clap can treat a required value as
    // a command, e.g. `--mode rpc` or `--agent-dir private`. Attach
    // only that value, leaving optional and multi-value flags alone.
    let range = flag.get_num_args().expect("flag takes values");
    if range.min_values() == 1
        && range.max_values() == 1
        && let Some(value) = args.next_if(|next| {
            next.to_str()
                .is_some_and(|word| scope.find_subcommand(word).is_some())
        })
    {
        let option = normalized.last_mut().expect("option already emitted");
        option.push("=");
        option.push(value);
        return;
    }
    let maximum = range.max_values();
    let hyphens = flag.is_allow_hyphen_values_set();
    for _ in 0..maximum {
        match args
            .next_if(|next| hyphens || next == "-" || !next.as_encoded_bytes().starts_with(b"-"))
        {
            Some(value) => normalized.push(value),
            None => break,
        }
    }
}

/// An option clap refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// An option the command does not define, as clap names it: `--name`
    /// for `--name=value`, and `-x` for the `x` of a cluster such as `-px`.
    Unknown(String),
    /// An option without the value it takes, as typed: `--model`, `-e`,
    /// `-xt`, or a cluster such as `-pt` that ends with it.
    MissingValue(String),
    /// An option with a fixed set of values given another one.
    InvalidValue { flag: String, value: String },
}

/// Reads `line` with `command`, leaving out each option [`Line::refused`]
/// names and each option clap refuses as unknown, as missing its value or,
/// for an option with a fixed set of values, as given another one, with
/// that value. Returns what it read and the options it left out, in
/// command-line order, or `None` when another error remains, or more than
/// [`MOST_REFUSED`] such options, which then stands as clap reports it.
pub fn read_leniently(line: &Line, mut command: Command) -> Option<(ArgMatches, Vec<Refused>)> {
    // Where each argument left stood on the command line, since clap can
    // refuse a later argument before an earlier option's missing value.
    let (mut positions, mut args): (Vec<usize>, Vec<OsString>) = line
        .args
        .iter()
        .cloned()
        .enumerate()
        .filter(|(index, _)| !line.unknown.contains(index))
        .unzip();
    let mut refused: Vec<(usize, Refused)> =
        line.unknown.iter().copied().zip(line.refused()).collect();
    // Each pass but the last leaves out at least one argument after the
    // program name.
    for _ in 0..args.len().min(MOST_REFUSED + 1) {
        let error = match command.try_get_matches_from_mut(&args) {
            Ok(matches) => {
                refused.sort_by_key(|(position, _)| *position);
                return Some((
                    matches,
                    refused.into_iter().map(|(_, option)| option).collect(),
                ));
            }
            Err(error) => error,
        };
        let failure = Failure::of(&error);
        if !matches!(
            failure.kind,
            ErrorKind::UnknownArgument | ErrorKind::InvalidValue
        ) {
            return None;
        }
        let at = stopped_at(&mut command, &args, &failure);
        let (problem, mut range) = classify(&error, &args, at, line.typed(positions[at]))?;
        // Only the diagnostic pass discards a detached value. Otherwise
        // clap mistakes it for the chat ID or an extra positional and
        // masks the unknown option with a second parse error.
        if failure.kind == ErrorKind::UnknownArgument
            && line
                .resume_or_continue
                .is_some_and(|start| positions[at] > start)
            && !args[at].as_encoded_bytes().contains(&b'=')
            && args
                .get(range.end)
                .is_some_and(|next| !next.as_encoded_bytes().starts_with(b"-"))
        {
            range.end += 1;
        }
        refused.push((positions[range.start], problem));
        args.drain(range.clone());
        positions.drain(range);
    }
    None
}

/// What identifies a parse error: its kind, the argument it names and the
/// value it names.
#[derive(Debug, PartialEq, Eq)]
struct Failure {
    kind: ErrorKind,
    argument: Option<String>,
    value: Option<String>,
}

impl Failure {
    fn of(error: &clap::Error) -> Self {
        Self {
            kind: error.kind(),
            argument: context(error, ContextKind::InvalidArg),
            value: context(error, ContextKind::InvalidValue),
        }
    }

    /// Whether an option lacks its value, or was given an empty one, which
    /// is how clap reports both.
    fn is_missing_value(&self) -> bool {
        self.kind == ErrorKind::InvalidValue && self.value.as_deref().is_none_or(str::is_empty)
    }
}

fn context(error: &clap::Error, kind: ContextKind) -> Option<String> {
    match error.get(kind)? {
        ContextValue::String(text) => Some(text.clone()),
        _ => None,
    }
}

/// The index of the argument clap stopped at in `args`, which fail as
/// `failure` says. Clap reads arguments in order and stops at the first it
/// refuses, so every prefix that holds that argument fails the same way. A
/// shorter prefix can fail the same way only by cutting an option off from
/// its value, so the argument is the first of the last run of prefixes
/// that fail as the whole line does. That takes a parse for each argument
/// after it, except when no option lacks a value: then only the prefixes
/// that hold the argument fail that way, and a binary search finds the
/// shortest. Clap checks an option's value only after the arguments of a
/// subcommand that follows it, which can fail otherwise in a shorter
/// prefix, so [`classify`] makes sure the argument found holds the value.
fn stopped_at(command: &mut Command, args: &[OsString], failure: &Failure) -> usize {
    let fails = |end: usize| {
        command
            .try_get_matches_from_mut(&args[..end])
            .is_err_and(|error| Failure::of(&error) == *failure)
    };
    if failure.is_missing_value() {
        last_run_start(args.len(), fails)
    } else {
        first_failing(args.len(), fails)
    }
}

/// The index of the argument that starts the last run of prefixes of a
/// line of `len` arguments for which `fails` holds, given the prefix's
/// length, or 1, after the program name.
fn last_run_start(len: usize, mut fails: impl FnMut(usize) -> bool) -> usize {
    let mut at = len.saturating_sub(1);
    while at > 1 && fails(at) {
        at -= 1;
    }
    at
}

/// The index of the last argument of the shortest prefix of a line of
/// `len` arguments for which `fails` holds, when it holds for the prefixes
/// at least that long alone, or 1, after the program name.
fn first_failing(len: usize, mut fails: impl FnMut(usize) -> bool) -> usize {
    // The program name alone parses, and the whole line fails.
    let (mut parses, mut failing) = (1, len.max(2));
    while failing - parses > 1 {
        let middle = parses + (failing - parses) / 2;
        if fails(middle) {
            failing = middle;
        } else {
            parses = middle;
        }
    }
    failing - 1
}

/// What clap refused at the argument `at`, which was typed as `typed`, and
/// the arguments to leave out for it: the option, with its value when it
/// has one.
fn classify(
    error: &clap::Error,
    args: &[OsString],
    at: usize,
    typed: &OsStr,
) -> Option<(Refused, Range<usize>)> {
    let named = context(error, ContextKind::InvalidArg)?;
    // A value of an option, such as `--tui-mode <TUI_MODE>`, is named with
    // its value names.
    let flag = named.split_whitespace().next()?.to_owned();
    if !flag.starts_with('-') || flag == "-" {
        return None;
    }
    match error.kind() {
        ErrorKind::UnknownArgument => Some((Refused::Unknown(flag), at..at + 1)),
        ErrorKind::InvalidValue => {
            let value = context(error, ContextKind::InvalidValue).unwrap_or_default();
            let token = args.get(at)?.to_string_lossy();
            let is_option = token.starts_with('-') && token != "-";
            // Clap checks an option's value only after the arguments of a
            // subcommand that follows it, so the argument found can be one
            // of those, which is then not the value refused.
            let (given, range) = if !is_option {
                // Clap stopped at the value, which follows its option.
                if token != value {
                    return None;
                }
                (Some(value.clone()), at.checked_sub(1)?..at + 1)
            } else if let Some((_, attached)) = token
                .strip_prefix("--")
                .and_then(|long| long.split_once('='))
            {
                if attached != value {
                    return None;
                }
                (Some(attached.to_owned()), at..at + 1)
            } else {
                match args.get(at + 1).map(|next| next.to_string_lossy()) {
                    // A shorter prefix that cut the option off from its value
                    // failed the same way.
                    Some(next) if next == value && (!next.starts_with('-') || next == "-") => {
                        (Some(value.clone()), at..at + 2)
                    }
                    _ => (None, at..at + 1),
                }
            };
            let fixed = matches!(
                error.get(ContextKind::ValidValue),
                Some(ContextValue::Strings(values)) if !values.is_empty()
            );
            match given {
                // Named as typed, so that a short option, `-xt` among them,
                // reads as one.
                None if value.is_empty() => Some((
                    Refused::MissingValue(typed.to_string_lossy().into_owned()),
                    range,
                )),
                Some(value) if fixed => Some((Refused::InvalidValue { flag, value }, range)),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_flags::OrderedFlag;
    use clap::{ArgAction, CommandFactory};

    fn normalized(command: Command, argv: &[&str]) -> Line {
        normalize(
            std::iter::once("quip")
                .chain(argv.iter().copied())
                .map(OsString::from),
            command,
        )
    }

    fn run(command: Command, argv: &[&str]) -> Vec<String> {
        normalized(command, argv)
            .args
            .into_iter()
            .skip(1)
            .map(|arg| arg.into_string().unwrap())
            .collect()
    }

    fn quip(argv: &[&str]) -> Vec<String> {
        run(crate::Arguments::command(), argv)
    }

    /// `argv` as Quip's command line, normalized.
    fn line(argv: &[&str]) -> Line {
        normalized(crate::Arguments::command(), argv)
    }

    #[test]
    fn rewrites_the_chat_arguments_and_leaves_the_rest() {
        let table: &[(&[&str], &[&str])] = &[
            // The search argument, unless it looks like a flag or a file.
            (&["--list-models", "qwen"], &["--list-models=qwen"]),
            (&["--list-models"], &["--list-models"]),
            (&["--list-models", "-p"], &["--list-models", "-p"]),
            (
                &["--list-models", "@notes.md"],
                &["--list-models", "@notes.md"],
            ),
            (&["--list-models", ""], &["--list-models="]),
            (&["--list-models=qwen"], &["--list-models=qwen"]),
            (
                &["-p", "--list-models", "qwen standard", "hello"],
                &["-p", "--list-models=qwen standard", "hello"],
            ),
            // Values are never rewritten, even when they start with a dash.
            (
                &["--model", "--list-models", "x"],
                &["--model", "--list-models", "x"],
            ),
            (
                &["--thinking", "--list-models"],
                &["--thinking", "--list-models"],
            ),
            (
                &["--export", "a.jsonl", "--list-models", "x"],
                &["--export", "a.jsonl", "--list-models=x"],
            ),
            (
                &["--state-dir", "/tmp/s", "--list-models", "x"],
                &["--state-dir", "/tmp/s", "--list-models=x"],
            ),
            // Nothing after `--`.
            (&["--", "--list-models", "x"], &["--", "--list-models", "x"]),
            // After resume and continue, but not after other subcommands.
            (
                &["resume", "ID", "--list-models", "x"],
                &["resume", "ID", "--list-models=x"],
            ),
            (
                &["continue", "--list-models", "x"],
                &["continue", "--list-models=x"],
            ),
            (
                &["session", "rename", "ID", "--list-models", "x"],
                &["session", "rename", "ID", "--list-models", "x"],
            ),
            (
                &["setup", "--list-models", "x"],
                &["setup", "--list-models", "x"],
            ),
            // The short forms of the tool flags become their long flags.
            (&["-nt", "hello"], &["--no-tools", "hello"]),
            (
                &["-nbt", "-xt", "bash"],
                &["--no-builtin-tools", "--exclude-tools", "bash"],
            ),
            // A tool list is a value, even when it starts with a dash.
            (&["-t", "-nt", "-nt"], &["-t", "-nt", "--no-tools"]),
            (&["--tools", "-nbt"], &["--tools", "-nbt"]),
            (&["-pt", "-xt"], &["-pt", "-xt"]),
            // The short forms of the flags Quip refuses become their long
            // flags too, so the refusal names them.
            (&["-ne", "hello"], &["--no-extensions", "hello"]),
            (
                &["-ns", "-np", "-nc"],
                &["--no-skills", "--no-prompt-templates", "--no-context-files"],
            ),
            // `-na` is `--no-approve` wherever the chat flags are read.
            (&["-na", "hello"], &["--no-approve", "hello"]),
            (&["-a", "-na"], &["-a", "--no-approve"]),
            (&["continue", "-na"], &["continue", "--no-approve"]),
            (&["--model", "-na"], &["--model", "-na"]),
            (&["-p", "--", "-na"], &["-p", "--", "-na"]),
            (
                &["session", "rename", "ID", "-na"],
                &["session", "rename", "ID", "-na"],
            ),
            // Other short flags stay as typed.
            (&["-x", "@file.md"], &["-x", "@file.md"]),
            (&["-e", "-nt"], &["-e", "-nt"]),
        ];
        for (argv, expected) in table {
            assert_eq!(quip(argv), *expected, "{argv:?}");
        }
    }

    #[test]
    fn rewrites_upstream_multi_character_short_flags_where_the_long_flag_exists() {
        let table: &[(&[&str], &[&str])] = &[
            (&["-nt", "hello"], &["--no-tools", "hello"]),
            (&["-nbt"], &["--no-builtin-tools"]),
            // The rewritten flag's value is copied as is.
            (
                &["-xt", "-nt", "-nt"],
                &["--exclude-tools", "-nt", "--no-tools"],
            ),
            // `-n` takes a value, so `-nt` after it is the name.
            (&["-n", "-nt"], &["-n", "-nt"]),
            (&["--name", "-nt", "-nt"], &["--name", "-nt", "--no-tools"]),
            // Upstream takes any next argument as --theme's path, but none that
            // starts with a dash as --use-theme's name.
            (
                &["--theme", "-nt", "-nt"],
                &["--theme", "-nt", "--no-tools"],
            ),
            (&["--use-theme", "-nt"], &["--use-theme", "--no-tools"]),
            (
                &["--use-theme", "dark", "-nt"],
                &["--use-theme", "dark", "--no-tools"],
            ),
            (&["-pn", "-nt"], &["-pn", "-nt"]),
            (&["--", "-nt"], &["--", "-nt"]),
            (&["resume", "-nt"], &["resume", "--no-tools"]),
            (
                &["session", "rename", "ID", "-nt"],
                &["session", "rename", "ID", "-nt"],
            ),
        ];
        for (argv, expected) in table {
            assert_eq!(quip(argv), *expected, "{argv:?}");
        }
    }

    /// A short flag whose long flag the command lacks stays as typed, and
    /// is refused rather than read as `-n e`.
    #[test]
    fn a_multi_character_short_flag_stays_as_typed_without_its_long_flag() {
        let command = || {
            Command::new("quip")
                .arg(Arg::new("name").short('n').action(ArgAction::Set))
                .arg(
                    Arg::new("no-tools")
                        .long("no-tools")
                        .action(ArgAction::SetTrue),
                )
        };
        assert_eq!(
            run(command(), &["-ne", "-nt", "-na"]),
            ["-ne", "--no-tools", "-na"]
        );
        assert_eq!(
            normalized(command(), &["-ne", "-nt", "-na"]).refused(),
            [unknown("-ne"), unknown("-na")]
        );
    }

    /// `-n` with its value attached begins like a multi-character short
    /// flag, so it is refused as typed: a mistyped `-nt` would otherwise
    /// name the chat and leave its tools on.
    #[test]
    fn a_name_flag_with_its_value_attached_is_refused_as_typed() {
        for (argv, expected) in [
            (&["-ntt", "hello"][..], &["-ntt"][..]),
            (&["-nfoo"], &["-nfoo"]),
            (&["-n=x"], &["-n=x"]),
            (&["-no-tools"], &["-no-tools"]),
            (&["-pnt", "hello"], &["-pnt"]),
            (&["-ntb", "-x", "-nbtt"], &["-ntb", "-nbtt"]),
            (&["resume", "-ntt"], &["-ntt"]),
            (&["--resume", "-ntt"], &["-ntt"]),
            // Not with its value apart, nor where it is a value or a word.
            (&["-n", "tt"], &[]),
            (&["-n", "-ntt"], &[]),
            (&["-pn", "-ntt"], &[]),
            (&["--name=tt"], &[]),
            (&["--model", "-ntt"], &[]),
            (&["-t", "-ntt"], &[]),
            (&["-nt", "-nbt", "-xt", "x"], &[]),
            (&["--", "-ntt"], &[]),
            (&["session", "rename", "ID", "-ntt"], &[]),
        ] {
            let line = line(argv);
            let typed: Vec<_> = line
                .refused()
                .into_iter()
                .map(|refused| match refused {
                    Refused::Unknown(flag) => flag,
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(typed, expected, "{argv:?}");
            // The line is kept as typed.
            assert_eq!(quip(argv).len(), argv.len(), "{argv:?}");
        }
        // Each is left out of the lenient read, in command-line order.
        let (arguments, refused) = lenient(&["-x", "-ntt", "--foo", "hi"]).unwrap();
        assert_eq!(refused, [unknown("-x"), unknown("-ntt"), unknown("--foo")]);
        assert_eq!(arguments.chat.name, None);
        assert!(!arguments.chat.no_tools);
        assert_eq!(arguments.prompt, ["hi"]);
        let (arguments, refused) = lenient(&["-n=x", "-n", "kept"]).unwrap();
        assert_eq!(refused, [unknown("-n=x")]);
        assert_eq!(arguments.chat.name.as_deref(), Some("kept"));
    }

    /// Reads `argv` leniently with Quip's command, as its arguments and the
    /// options left out.
    fn lenient(argv: &[&str]) -> Option<(crate::Arguments, Vec<Refused>)> {
        use clap::FromArgMatches;
        let line = line(argv);
        let (mut matches, refused) = read_leniently(&line, crate::Arguments::command())?;
        Some((
            crate::Arguments::from_arg_matches_mut(&mut matches).unwrap(),
            refused,
        ))
    }

    fn unknown(flag: &str) -> Refused {
        Refused::Unknown(flag.into())
    }

    fn missing(flag: &str) -> Refused {
        Refused::MissingValue(flag.into())
    }

    fn invalid(value: &str) -> Refused {
        Refused::InvalidValue {
            flag: "--tui-mode".into(),
            value: value.into(),
        }
    }

    #[test]
    fn a_lenient_read_leaves_out_each_refused_option_in_command_line_order() {
        for (argv, expected, prompt) in [
            (
                &["--foo", "hello"][..],
                vec![unknown("--foo")],
                &["hello"][..],
            ),
            (&["--foo=bar", "hi"], vec![unknown("--foo")], &["hi"]),
            (
                &["hi", "-x", "-y"],
                vec![unknown("-x"), unknown("-y")],
                &["hi"],
            ),
            // A cluster is left out whole and named by its refused letter.
            (&["-pz", "hi"], vec![unknown("-z")], &["hi"]),
            // Only the last `--model` lacks its value.
            (&["--model", "a", "--model"], vec![missing("--model")], &[]),
            (&["hi", "-t"], vec![missing("-t")], &["hi"]),
            (&["-n"], vec![missing("-n")], &[]),
            (&["--name"], vec![missing("--name")], &[]),
            (&["--session"], vec![missing("--session")], &[]),
            // A short option, as typed, also one the normalizer rewrote,
            // or the cluster that ends with it.
            (&["-e"], vec![missing("-e")], &[]),
            (&["hi", "-xt"], vec![missing("-xt")], &["hi"]),
            (&["--exclude-tools"], vec![missing("--exclude-tools")], &[]),
            (&["-pt"], vec![missing("-pt")], &[]),
            (&["-pn"], vec![missing("-pn")], &[]),
            // A fixed set of values: missing, empty, or another.
            (&["--tui-mode"], vec![missing("--tui-mode")], &[]),
            (&["--tui-mode", "", "hi"], vec![invalid("")], &["hi"]),
            (
                &["--tui-mode", "wide", "hi"],
                vec![invalid("wide")],
                &["hi"],
            ),
            (&["--tui-mode=wide", "hi"], vec![invalid("wide")], &["hi"]),
            // Clap checks the value after the subcommand's arguments.
            (
                &["--tui-mode", "q", "resume", "-xt", "a", "--thinking"],
                vec![invalid("q"), missing("--thinking")],
                &[],
            ),
            // Clap refuses `-x` before the missing value it follows.
            (
                &["-y", "--tui-mode", "-x", "--foo"],
                vec![
                    unknown("-y"),
                    missing("--tui-mode"),
                    unknown("-x"),
                    unknown("--foo"),
                ],
                &[],
            ),
        ] {
            let (arguments, refused) = lenient(argv).unwrap_or_else(|| panic!("{argv:?}"));
            assert_eq!(refused, expected, "{argv:?}");
            assert_eq!(arguments.prompt, prompt, "{argv:?}");
        }
        let (arguments, refused) = lenient(&["--model", "a", "--model"]).unwrap();
        assert_eq!(arguments.chat.model.as_deref(), Some("a"));
        assert_eq!(refused.len(), 1);
        // A subcommand's options too; the caller decides what to report.
        let (arguments, refused) = lenient(&["resume", "--foo", "-t"]).unwrap();
        assert!(matches!(
            arguments.command,
            Some(crate::Action::Resume { .. })
        ));
        assert_eq!(refused, [unknown("--foo"), missing("-t")]);
        let (arguments, refused) = lenient(&["status", "--foo"]).unwrap();
        assert!(matches!(
            arguments.command,
            Some(crate::Action::Status { json: false })
        ));
        assert_eq!(refused, [unknown("--foo")]);
        let (_, refused) = lenient(&["--model", "a"]).unwrap();
        assert!(refused.is_empty());
    }

    /// Where clap stopped is found by a binary search unless an option
    /// lacks its value, and the search lands where the scan of every
    /// prefix does.
    #[test]
    fn the_refused_argument_is_found_with_fewer_parses() {
        let lines: &[&[&str]] = &[
            &["--foo", "hello"],
            &["hello", "world", "--foo=bar"],
            &["hi", "-x", "-y"],
            &["-pz", "hi"],
            &["--tui-mode", "wide", "hi"],
            &["--tui-mode=wide", "hi"],
            &["--tui-mode", "regular", "--tui-mode", "wide"],
            &["-y", "--tui-mode", "-x", "--foo"],
            &["--model", "--foo", "--foo", "x"],
            &["--model", "a", "--model", "b", "--bar", "c"],
            &["-t", "--foo", "-x", "-t", "-y"],
            &["--export", "a.jsonl", "b.html", "--foo"],
            &["resume", "--foo", "-t"],
            &["continue", "-p", "hi", "-x"],
            &["-p", "hello", "-y", "--", "--foo"],
            &["status", "--foo"],
        ];
        for argv in lines {
            let args = line(argv).args;
            let mut command = crate::Arguments::command();
            let Err(error) = command.try_get_matches_from_mut(&args) else {
                panic!("{argv:?}");
            };
            let failure = Failure::of(&error);
            assert!(!failure.is_missing_value(), "{argv:?}");
            let mut fails = |end: usize| {
                command
                    .try_get_matches_from_mut(&args[..end])
                    .is_err_and(|error| Failure::of(&error) == failure)
            };
            let found = first_failing(args.len(), &mut fails);
            assert_eq!(found, last_run_start(args.len(), &mut fails), "{argv:?}");
            assert_eq!(found, stopped_at(&mut command, &args, &failure), "{argv:?}");
        }
        // With a long prompt after it, the binary search parses a prefix a
        // few times rather than once for each word.
        let words: Vec<String> = (0..4000).map(|word| word.to_string()).collect();
        let args: Vec<OsString> = ["quip", "-x"]
            .into_iter()
            .map(OsString::from)
            .chain(words.iter().map(OsString::from))
            .collect();
        let mut command = crate::Arguments::command();
        let failure = Failure::of(&command.try_get_matches_from_mut(&args).unwrap_err());
        let mut parses = 0;
        let at = first_failing(args.len(), |end| {
            parses += 1;
            command
                .try_get_matches_from_mut(&args[..end])
                .is_err_and(|error| Failure::of(&error) == failure)
        });
        assert_eq!(at, 1);
        assert!(parses <= 12, "{parses}");
    }

    /// Past the limit on refused options, clap's own error stands.
    #[test]
    fn a_lenient_read_gives_up_after_the_most_refused_options() {
        let most = vec!["-x"; MOST_REFUSED];
        let (_, refused) = lenient(&most).unwrap();
        assert_eq!(refused, vec![unknown("-x"); MOST_REFUSED]);
        let more = vec!["-x"; MOST_REFUSED + 1];
        assert!(lenient(&more).is_none());
        // The options the normalizer refused do not count.
        let mut mixed = vec!["-ntt"; MOST_REFUSED];
        mixed.extend(vec!["--foo"; MOST_REFUSED]);
        let (_, refused) = lenient(&mixed).unwrap();
        assert_eq!(refused.len(), 2 * MOST_REFUSED);
    }

    /// Any other error stands, as clap reports it.
    #[test]
    fn a_lenient_read_gives_up_on_other_errors() {
        for argv in [
            &["--resume", "--continue"][..],
            &["--foo", "--resume", "--continue"],
            &["--state-dir", ""],
            &["--state-dir="],
            &["resume", "a", "b"],
            &["resume", "not-an-id"],
            &["--help"],
        ] {
            assert!(lenient(argv).is_none(), "{argv:?}");
        }
    }

    #[test]
    fn the_rewritten_arguments_parse_as_upstream_reads_them() {
        let parse = |argv: &[&str]| {
            use clap::FromArgMatches;
            let matches = crate::Arguments::command()
                .try_get_matches_from(line(argv).args)
                .unwrap();
            crate::Arguments::from_arg_matches(&matches).unwrap()
        };
        for name in ["private", "status", "resume"] {
            for flag in ["--name", "-n"] {
                let named = parse(&[flag, name, "hello"]);
                assert_eq!(named.chat.name.as_deref(), Some(name));
                assert!(named.command.is_none());
                assert_eq!(named.prompt, ["hello"]);
            }
        }
        let named = parse(&["--name", "resume", "continue"]);
        assert_eq!(named.chat.name.as_deref(), Some("resume"));
        assert!(matches!(
            named.command,
            Some(crate::Action::Continue { .. })
        ));
        let rpc = parse(&["--mode", "rpc", "-nt"]);
        assert!(matches!(rpc.mode, Some(crate::ChatMode::Rpc)));
        assert!(rpc.command.is_none() && rpc.chat.no_tools);
        assert_eq!(
            line(&["--", "--mode", "rpc"]).args,
            ["quip", "--", "--mode", "rpc"]
        );
        let listed = parse(&["--list-models", "qwen", "hello"]);
        assert_eq!(listed.chat.list_models, Some(Some("qwen".into())));
        assert_eq!(listed.prompt, ["hello"]);
        let bare = parse(&["--list-models", "@notes.md"]);
        assert_eq!(bare.chat.list_models, Some(None));
        assert_eq!(bare.prompt, ["@notes.md"]);
        assert_eq!(
            parse(&["--list-models", ""]).chat.list_models,
            Some(Some(String::new()))
        );
        let resumed = parse(&["--list-models", "a", "resume", "--list-models"]);
        assert_eq!(resumed.chat_flags().list_models, Some(None));
        let tools = parse(&["-nt", "-xt", "-nt", "-t", "-bash", "--", "-nt"]);
        assert!(tools.chat.no_tools && !tools.chat.no_builtin_tools);
        assert_eq!(
            tools.chat.ordered,
            [
                OrderedFlag::ExcludeTools("-nt".into()),
                OrderedFlag::Tools("-t", "-bash".into()),
            ]
        );
        assert_eq!(tools.prompt, ["-nt"]);
        let resumed = parse(&["-xt", "a", "resume", "-nbt", "-xt", "b"]).chat_flags();
        assert!(resumed.no_builtin_tools);
        assert_eq!(
            resumed.ordered,
            [
                OrderedFlag::ExcludeTools("a".into()),
                OrderedFlag::ExcludeTools("b".into()),
            ]
        );
        assert_eq!(resumed.setup().0.tools.unwrap().exclude, ["b"]);
        let named = parse(&["-n", "-nt", "-nt", "resume", "--name", "-na"]);
        assert!(named.chat.no_tools);
        assert_eq!(named.chat.name.as_deref(), Some("-nt"));
        assert_eq!(named.chat_flags().name.as_deref(), Some("-na"));
        let approved = parse(&["-na", "resume", "-a"]);
        assert_eq!(approved.chat_flags().setup().0.approve, Some(true));
        let refused = parse(&["-a", "-na", "hello"]);
        assert_eq!(refused.chat_flags().setup().0.approve, Some(false));
        assert_eq!(refused.prompt, ["hello"]);
    }
}
