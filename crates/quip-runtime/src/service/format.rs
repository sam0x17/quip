//! Literal service-manager formats. Filesystem ownership and executable identity
//! are checked by the installer before these strings are written.

use crate::binding::InstallationName;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fmt,
    path::{Component, Path, PathBuf},
};

pub(super) struct RenderSpec {
    pub(super) name: InstallationName,
    pub(super) executable: PathBuf,
    pub(super) arguments: Vec<OsString>,
    pub(super) working_directory: PathBuf,
    pub(super) stdout: PathBuf,
    pub(super) stderr: PathBuf,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) label: String,
}

impl fmt::Debug for RenderSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RenderSpec")
            .field("label", &self.label)
            .field("argument_count", &self.arguments.len())
            .field("environment_count", &self.environment.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FormatError {
    field: &'static str,
    reason: &'static str,
}

impl FormatError {
    fn new(field: &'static str, reason: &'static str) -> Self {
        Self { field, reason }
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid service {}: {}", self.field, self.reason)
    }
}

impl std::error::Error for FormatError {}

struct Validated<'a> {
    executable: &'a str,
    arguments: Vec<&'a str>,
    working_directory: &'a str,
    stdout: &'a str,
    stderr: &'a str,
}

fn text<'a>(value: &'a str, field: &'static str) -> Result<&'a str, FormatError> {
    if value
        .chars()
        .any(|character| character.is_control() || matches!(character, '\u{fffe}' | '\u{ffff}'))
    {
        return Err(FormatError::new(
            field,
            "contains a control or XML-invalid character",
        ));
    }
    Ok(value)
}

fn os_text<'a>(value: &'a OsStr, field: &'static str) -> Result<&'a str, FormatError> {
    text(
        value
            .to_str()
            .ok_or_else(|| FormatError::new(field, "must be valid UTF-8"))?,
        field,
    )
}

fn path<'a>(value: &'a Path, field: &'static str, file: bool) -> Result<&'a str, FormatError> {
    let result = os_text(value.as_os_str(), field)?;
    if !value.is_absolute() {
        return Err(FormatError::new(field, "must be absolute"));
    }
    if value
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(FormatError::new(field, "must not contain parent traversal"));
    }
    if file && (value.file_name().is_none() || result.ends_with('/') || result.ends_with("/.")) {
        return Err(FormatError::new(field, "must identify a file"));
    }
    Ok(result)
}

fn validate(spec: &RenderSpec) -> Result<Validated<'_>, FormatError> {
    if spec.label.is_empty()
        || !spec
            .label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(FormatError::new(
            "label",
            "must contain only ASCII letters, digits, '.', '_' or '-'",
        ));
    }
    for (name, value) in &spec.environment {
        let mut bytes = name.bytes();
        if !bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(FormatError::new(
                "environment name",
                "must be a portable identifier",
            ));
        }
        text(value, "environment value")?;
    }
    Ok(Validated {
        executable: path(&spec.executable, "executable", true)?,
        arguments: spec
            .arguments
            .iter()
            .map(|argument| os_text(argument, "argument"))
            .collect::<Result<_, _>>()?,
        working_directory: path(&spec.working_directory, "working directory", false)?,
        stdout: path(&spec.stdout, "stdout path", true)?,
        stderr: path(&spec.stderr, "stderr path", true)?,
    })
}

fn xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        escaped.push_str(match character {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&apos;",
            _ => {
                escaped.push(character);
                continue;
            }
        });
    }
    escaped
}

// A per-user domain can exist with only an SSH login. Keep this exact
// addition identifiable when reading desktop-only registrations on upgrade.
pub(crate) const BACKGROUND: &str =
    "  <key>LimitLoadToSessionType</key><string>Background</string>\n";

#[cfg(test)]
fn launchd(spec: &RenderSpec) -> Result<String, FormatError> {
    launchd_registration(spec, false)
}

pub(super) fn launchd_registration(
    spec: &RenderSpec,
    background: bool,
) -> Result<String, FormatError> {
    let values = validate(spec)?;
    let mut plist = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    plist.push_str(&format!(
        "  <key>Label</key><string>{}</string>\n  <key>Program</key><string>{}</string>\n  <key>ProgramArguments</key>\n  <array>\n",
        xml(&spec.label), xml(values.executable),
    ));
    for argument in std::iter::once(values.executable).chain(values.arguments) {
        plist.push_str(&format!("    <string>{}</string>\n", xml(argument)));
    }
    plist.push_str("  </array>\n  <key>EnvironmentVariables</key>\n  <dict>\n");
    for (name, value) in &spec.environment {
        plist.push_str(&format!(
            "    <key>{}</key><string>{}</string>\n",
            xml(name),
            xml(value),
        ));
    }
    plist.push_str(&format!(
        "  </dict>\n  <key>WorkingDirectory</key><string>{}</string>\n  <key>StandardOutPath</key><string>{}</string>\n  <key>StandardErrorPath</key><string>{}</string>\n",
        xml(values.working_directory), xml(values.stdout), xml(values.stderr),
    ));
    if background {
        plist.push_str(BACKGROUND);
    }
    plist.push_str(
        "  <key>RunAtLoad</key><true/>\n\
           <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
           <key>ThrottleInterval</key><integer>10</integer>\n\
           <key>ExitTimeOut</key><integer>30</integer>\n\
           <key>Umask</key><integer>63</integer>\n\
         </dict>\n</plist>\n",
    );
    Ok(plist)
}

/// ExecStart and Environment use word parsing with C escapes and specifiers.
/// Dollars remain literal: ExecStart disables environment expansion with ':',
/// and Environment does not perform dollar expansion in the first place.
fn systemd_word(value: &str) -> String {
    let mut escaped = String::from("\"");
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '%' => escaped.push_str("%%"),
            _ => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

/// These directives take raw paths, not quoted words. Their parser strips
/// surrounding whitespace and treats a final backslash as line continuation.
fn systemd_path(value: &str, field: &'static str) -> Result<String, FormatError> {
    if value.ends_with(|character: char| character.is_ascii_whitespace()) {
        return Err(FormatError::new(
            field,
            "systemd cannot preserve trailing whitespace",
        ));
    }
    let mut escaped = value.replace('%', "%%");
    if escaped.ends_with('\\') {
        // Line continuation is checked before the parser trims this padding.
        escaped.push(' ');
    }
    Ok(escaped)
}

pub(super) fn systemd(spec: &RenderSpec) -> Result<String, FormatError> {
    let values = validate(spec)?;
    // systemd rejects these executable-path characters even after unquoting.
    // They remain supported in arguments, environment values and scalar paths.
    if values.executable.contains(['\'', '"', '\\']) {
        return Err(FormatError::new(
            "executable",
            "systemd forbids quotes and backslashes in executable paths",
        ));
    }
    let cwd = systemd_path(values.working_directory, "working directory")?;
    let stdout = systemd_path(values.stdout, "stdout path")?;
    let stderr = systemd_path(values.stderr, "stderr path")?;
    // Pending updates compare rendered unit bytes with the saved registration.
    let mut unit = format!(
        "[Unit]\nDescription={} daemon ({})\n\n[Service]\nType=exec\nExecStart=:{}",
        spec.name.as_str(),
        spec.label,
        systemd_word(values.executable),
    );
    for argument in values.arguments {
        unit.push(' ');
        unit.push_str(&systemd_word(argument));
    }
    unit.push('\n');
    for (name, value) in &spec.environment {
        unit.push_str("Environment=");
        unit.push_str(&systemd_word(&format!("{name}={value}")));
        unit.push('\n');
    }
    unit.push_str(&format!(
        "WorkingDirectory={cwd}\nStandardInput=null\nStandardOutput=append:{stdout}\nStandardError=append:{stderr}\n",
    ));
    unit.push_str(
        "UMask=0077\nRestart=on-failure\nRestartSec=5s\nTimeoutStopSec=30s\n\n[Install]\nWantedBy=default.target\n",
    );
    Ok(unit)
}

/// The label and program of a property list exactly as [`launchd`] renders
/// one, or `None` for anything else.
pub(super) fn launchd_identity(plist: &str) -> Option<(String, String)> {
    let field = |prefix: &str| {
        let start = plist.find(prefix)? + prefix.len();
        let value = &plist[start..][..plist[start..].find("</string>")?];
        unxml(value).filter(|value| !value.contains('\n'))
    };
    Some((
        field("\n  <key>Label</key><string>")?,
        field("\n  <key>Program</key><string>")?,
    ))
}

fn unxml(value: &str) -> Option<String> {
    const ENTITIES: [(&str, char); 5] = [
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&apos;", '\''),
    ];
    let mut text = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find(['&', '<', '>']) {
        text.push_str(&rest[..index]);
        rest = &rest[index..];
        let (entity, character) = ENTITIES
            .into_iter()
            .find(|(entity, _)| rest.starts_with(entity))?;
        text.push(character);
        rest = &rest[entity.len()..];
    }
    text.push_str(rest);
    Some(text)
}

/// The label and program of a unit exactly as [`systemd`] renders one, or
/// `None` for anything else.
pub(super) fn systemd_identity(unit: &str) -> Option<(String, String)> {
    let line = |prefix: &str| unit.lines().find_map(|line| line.strip_prefix(prefix));
    let (_, label) = line("Description=")?.split_once(" daemon (")?;
    let label = label.strip_suffix(')')?;
    // The first word of ExecStart, as `systemd_word` quotes it.
    let mut characters = line("ExecStart=:")?.strip_prefix('"')?.chars();
    let mut program = String::new();
    loop {
        match characters.next()? {
            '"' => break,
            '\\' => match characters.next()? {
                character @ ('\\' | '"') => program.push(character),
                _ => return None,
            },
            '%' => match characters.next()? {
                '%' => program.push('%'),
                _ => return None,
            },
            character => program.push(character),
        }
    }
    Some((label.to_owned(), program))
}

/// A registration as Quip renders one for `label` and `executable`, for
/// tests that need a registration file.
#[cfg(test)]
pub(crate) fn fixture(platform: super::ServicePlatform, label: &str, executable: &Path) -> String {
    let spec = RenderSpec {
        name: InstallationName::Quip,
        executable: executable.into(),
        arguments: vec!["daemon".into(), "serve-managed".into()],
        working_directory: "/".into(),
        stdout: "/tmp/quip-fixture.stdout.log".into(),
        stderr: "/tmp/quip-fixture.stderr.log".into(),
        environment: BTreeMap::new(),
        label: label.into(),
    };
    match platform {
        super::ServicePlatform::Launchd => launchd(&spec),
        super::ServicePlatform::Systemd => systemd(&spec),
    }
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_registrations_give_back_their_label_and_program() {
        let mut spec = spec();
        spec.executable = "/opt/quote\" '&<>/quip % $HOME\\".into();
        assert_eq!(
            launchd_identity(&launchd(&spec).unwrap()),
            Some((spec.label.clone(), spec.executable.display().to_string()))
        );
        // An environment variable named Label is not the job's label.
        spec.environment
            .insert("Label".into(), "io.example.other".into());
        assert_eq!(
            launchd_identity(&launchd(&spec).unwrap()).unwrap().0,
            spec.label
        );
        spec.executable = "/opt/user tools/quip % $HOME".into();
        assert_eq!(
            systemd_identity(&systemd(&spec).unwrap()),
            Some((spec.label.clone(), spec.executable.display().to_string()))
        );

        // Anything Quip does not write is not read as a registration.
        for text in [
            "fixture registration",
            "  <key>Label</key><string>x</string>",
            "\n  <key>Label</key><string>a&b</string>\n  <key>Program</key><string>/q</string>",
        ] {
            assert_eq!(launchd_identity(text), None, "{text}");
        }
        for text in [
            "Description=quip daemon (x)\nExecStart=/q\n",
            "Description=quip daemon (x)\nExecStart=:\"/q\\n\"\n",
            "Description=quip daemon (x)\nExecStart=:\"/q%h\"\n",
            "Description=quip daemon (x)\nExecStart=:\"/q\n",
            "Description=quip daemon x\nExecStart=:\"/q\"\n",
        ] {
            assert_eq!(systemd_identity(text), None, "{text}");
        }
    }

    fn spec() -> RenderSpec {
        RenderSpec {
            name: InstallationName::Strapon,
            executable: "/opt/user tools/quip % $HOME".into(),
            arguments: vec![
                "daemon".into(),
                "".into(),
                "space \"quote\" 'single' \\ % $HOME ${TOKEN};".into(),
            ],
            working_directory: "/home/example/work \"quote\" 'single' \\ % $HOME".into(),
            stdout: "/home/example/private logs/out % $HOME\\".into(),
            stderr: "/home/example/private logs/err \"quoted\".log".into(),
            environment: BTreeMap::from([
                ("EMPTY".into(), String::new()),
                ("TOKEN".into(), "secret &<>\"' \\ % $HOME ${USER}".into()),
            ]),
            label: "org.example.quip".into(),
        }
    }

    #[test]
    fn launchd_preserves_literal_arguments_and_private_failure_restart_policy() {
        let mut spec = spec();
        spec.executable = "/opt/quote\" '&<>/quip\\".into();
        let plist = launchd(&spec).unwrap();
        assert!(plist.contains(
            "<key>Program</key><string>/opt/quote&quot; &apos;&amp;&lt;&gt;/quip\\</string>"
        ));
        assert!(plist.contains("<string></string>"));
        assert!(
            plist.contains("<string>secret &amp;&lt;&gt;&quot;&apos; \\ % $HOME ${USER}</string>")
        );
        assert!(plist.contains("<key>SuccessfulExit</key><false/>"));
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
        assert!(!plist.contains("LimitLoadToSessionType"));
        let background = launchd_registration(&spec, true).unwrap();
        assert!(background.contains(BACKGROUND));
        assert_eq!(background.replace(BACKGROUND, ""), plist);
        assert!(plist.contains("<key>ThrottleInterval</key><integer>10</integer>"));
        assert!(plist.contains("<key>ExitTimeOut</key><integer>30</integer>"));
        assert!(plist.contains("<key>Umask</key><integer>63</integer>"));
        assert!(plist.contains(
            "<key>StandardOutPath</key><string>/home/example/private logs/out % $HOME\\</string>"
        ));
        assert!(!plist.contains("EnableGlobbing"));
        assert!(!plist.contains("/bin/sh"));
    }

    #[test]
    fn systemd_preserves_words_and_scalar_paths_without_shell_expansion() {
        let unit = systemd(&spec()).unwrap();
        assert!(unit.contains(concat!(
            "ExecStart=:\"/opt/user tools/quip %% $HOME\" \"daemon\" \"\" ",
            "\"space \\\"quote\\\" 'single' \\\\ %% $HOME ${TOKEN};\"\n",
        )));
        assert!(unit.contains("Environment=\"EMPTY=\"\n"));
        assert!(unit.contains("Environment=\"TOKEN=secret &<>\\\"' \\\\ %% $HOME ${USER}\"\n"));
        assert!(
            unit.contains("WorkingDirectory=/home/example/work \"quote\" 'single' \\ %% $HOME\n")
        );
        assert!(
            unit.contains("StandardOutput=append:/home/example/private logs/out %% $HOME\\ \n")
        );
        assert!(
            unit.contains("StandardError=append:/home/example/private logs/err \"quoted\".log\n")
        );
        for directive in [
            "Type=exec",
            "UMask=0077",
            "Restart=on-failure",
            "TimeoutStopSec=30s",
            "WantedBy=default.target",
        ] {
            assert!(
                unit.lines().any(|line| line == directive),
                "missing {directive}"
            );
        }
        assert!(!unit.contains("/bin/sh"));
    }

    #[test]
    fn systemd_keeps_legacy_registration_bytes() {
        let mut spec = spec();
        spec.label = "org.example.strapon".into();
        spec.executable = "/home/user/config/service/bin/digest/strapon".into();
        spec.arguments = vec!["daemon".into()];
        spec.working_directory = "/home/user".into();
        spec.stdout = "/home/user/state/logs/out".into();
        spec.stderr = "/home/user/state/logs/err".into();
        spec.environment.clear();
        assert_eq!(
            systemd(&spec).unwrap(),
            concat!(
                "[Unit]\nDescription=strapon daemon (org.example.strapon)\n\n",
                "[Service]\nType=exec\n",
                "ExecStart=:\"/home/user/config/service/bin/digest/strapon\" \"daemon\"\n",
                "WorkingDirectory=/home/user\nStandardInput=null\n",
                "StandardOutput=append:/home/user/state/logs/out\n",
                "StandardError=append:/home/user/state/logs/err\n",
                "UMask=0077\nRestart=on-failure\nRestartSec=5s\nTimeoutStopSec=30s\n\n",
                "[Install]\nWantedBy=default.target\n",
            )
        );
    }

    #[test]
    fn systemd_keeps_standalone_separators_and_variables_as_literal_arguments() {
        let mut spec = spec();
        spec.arguments = [";", "${TOKEN}", "$TOKEN", "λ ☃"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let unit = systemd(&spec).unwrap();
        assert!(unit.contains(
            "ExecStart=:\"/opt/user tools/quip %% $HOME\" \";\" \"${TOKEN}\" \"$TOKEN\" \"λ ☃\"\n"
        ));
    }

    #[test]
    fn invalid_inputs_never_enter_generated_configuration_or_diagnostics() {
        for invalid in [
            "secret\n[Service]",
            "secret\r",
            "secret\0",
            "secret\t",
            "secret\u{7f}",
            "secret\u{fffe}",
        ] {
            let mut spec = spec();
            spec.environment.insert("TOKEN".into(), invalid.into());
            for result in [launchd(&spec), systemd(&spec)] {
                let error = result.unwrap_err();
                assert!(!error.to_string().contains("secret"));
                assert!(!format!("{error:?}").contains("secret"));
            }
            assert!(!format!("{spec:?}").contains("secret"));
        }
        for name in ["", "1TOKEN", "A=B", "WITH SPACE", "INJECT\n", "λ"] {
            let mut spec = spec();
            spec.environment.insert(name.into(), "value".into());
            assert!(launchd(&spec).is_err());
            assert!(systemd(&spec).is_err());
        }
    }

    #[test]
    fn absolute_paths_and_clean_arguments_are_required() {
        for invalid in [
            "relative",
            "/tmp/../daemon",
            "/tmp/daemon\n",
            "/tmp/daemon\0",
            "/tmp/daemon/.",
            "/",
        ] {
            let mut spec = spec();
            spec.executable = invalid.into();
            assert!(launchd(&spec).is_err(), "accepted executable {invalid:?}");
            assert!(systemd(&spec).is_err(), "accepted executable {invalid:?}");
        }
        for field in ["cwd", "stdout", "stderr"] {
            let mut spec = spec();
            match field {
                "cwd" => spec.working_directory = "relative".into(),
                "stdout" => spec.stdout = "/logs/injected\nvalue".into(),
                _ => spec.stderr = "/logs/nul\0value".into(),
            }
            assert!(launchd(&spec).is_err());
            assert!(systemd(&spec).is_err());
        }
        let mut spec = spec();
        spec.arguments.push("argument\nnext directive".into());
        assert!(launchd(&spec).is_err());
        assert!(systemd(&spec).is_err());
    }

    #[test]
    fn systemd_rejects_unrepresentable_paths_instead_of_changing_them() {
        for executable in [
            "/opt/quote\"/daemon",
            "/opt/apostrophe'/daemon",
            "/opt/back\\slash/daemon",
        ] {
            let mut spec = spec();
            spec.executable = executable.into();
            assert!(launchd(&spec).is_ok());
            assert!(systemd(&spec).is_err());
        }
        let mut spec = spec();
        spec.stdout = "/logs/trailing space ".into();
        assert!(launchd(&spec).is_ok());
        assert!(systemd(&spec).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_input_is_rejected_without_lossy_conversion() {
        use std::os::unix::ffi::OsStringExt;
        let mut spec = spec();
        spec.arguments.push(OsString::from_vec(vec![0xff]));
        assert!(launchd(&spec).is_err());
        assert!(systemd(&spec).is_err());
        spec.arguments.pop();
        spec.executable = PathBuf::from(OsString::from_vec(b"/tmp/invalid-\xff".to_vec()));
        assert!(launchd(&spec).is_err());
        assert!(systemd(&spec).is_err());
    }
}
