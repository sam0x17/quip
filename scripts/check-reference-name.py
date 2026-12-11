#!/usr/bin/env python3
"""Fail when a tracked text file names the reference agent outside the allowlist.

Every file `git ls-files` lists is read, except binary ones. Each run of letters and
digits is split at camelCase boundaries, keeping a plural such as `IDs` or `APIs` whole,
and a word that equals the reference agent's two-letter name, or that name with an `s`
for its plural or possessive, ignoring case, is reported as `path:line` unless it lies
inside a literal that the allowlist names for that exact file. Each allowlisted literal
must cover exactly the number of occurrences the allowlist gives, so a new use of it, even
in the same file, fails, and so does a literal that no longer occurs, so the allowlist
cannot outlive its need. In Rust code an allowlisted literal may stand only in a constant
defined on one line or in a serde rename.
"""

import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# The name, spelled so this file never contains it as a word.
NAME = "p" + "i"

ALNUM = re.compile(r"[A-Za-z0-9]+")
# An all-capitals word followed by a lone `s`, such as `PIDs`, is one plural word, so
# its capitals are not split from it as a word of their own.
WORDS = re.compile(r"[A-Z]{2,}s(?![a-z])|[A-Z]+(?=[A-Z][a-z])|[A-Z]?[a-z]+|[A-Z]+|[0-9]+")


def _(*parts):
    """Join the parts of an allowlisted literal."""
    return "".join(parts)


# Rust lines that may hold an allowlisted literal: a constant defined on one line, or a
# serde rename.
RUST_SITE = re.compile(
    r'\s*(pub(\([a-z]+\))?\s+)?const\s+[A-Z][A-Z0-9_]*\s*:[^=]*=[^;]*;'
    r'|\s*#\[serde\(rename = "[^"]*"\)\]'
)

# Literals that code reads or writes as they are, by exact file, each with the number of
# occurrences of the name it covers in that file and the reason it stays.
ALLOWED = {
    "crates/quip-types/src/compat.rs": {
        _(NAME.upper(), "_CODING_AGENT_DIR"): (1, "Variable another coding agent reads for its configuration directory; Quip reads it to find that directory."),
        _(".", NAME, "/agent"): (1, "That agent's default configuration directory under the home directory; text a user sees names a file in it as compatible agent directory/<path>."),
        _('"', ".", NAME, '"'): (1, "That agent's project configuration directory, read for prompts, system files, skills and MCP servers; text a user sees names a file in it as legacy project directory/<path>."),
    },
    "crates/quip-types/src/message.rs": {
        _(NAME, "-v3"): (1, "The source_format journals keep for entries imported from version 3 session files."),
    },
    "crates/quip-types/src/journal.rs": {
        _(NAME, "_import_published"): (1, "The journal event's serialized name; existing journals hold it."),
    },
    "crates/quip-types/src/transfer.rs": {
        _(NAME, "_v3"): (1, "The SessionImportFormat value on the daemon wire; clients show SessionImportFormat::name."),
    },
    "crates/quip-store/src/transfer.rs": {
        _(NAME, "_revisions"): (1, "Count field name in written export files."),
        _(NAME, "_entries"): (1, "Count field name in written export files."),
        _(NAME, "_branches"): (1, "Count field name in written export files."),
        _(NAME, "_revision"): (1, "Record type name in written export files."),
        _(NAME, "_entry"): (1, "Record type name in written export files."),
        _(NAME, "_branch"): (1, "Record type name in written export files."),
    },
    "crates/quip-store/src/legacy_import.rs": {
        _(NAME, "_import_"): (5, "Table names of the shipped import schema, which existing journals hold."),
        _("reconvert-", NAME, ":"): (1, "Hash domain of reconversion requests; stored receipts hold its hashes."),
        _('"', NAME.capitalize(), ' import "'): (1, "Start of the shipped schema's trigger messages, which trigger_message replaces before an error leaves the store."),
    },
    "crates/quip-store/src/legacy_import/schema.sql": {
        _(NAME, "_import_"): (26, "Shipped migration: table, index and trigger names that existing journals hold."),
        _("'", NAME.capitalize(), " import "): (6, "Shipped migration: trigger messages stored in existing journals' schema; only an internal error raises one, and trigger_message replaces it."),
    },
    "crates/quip-store/src/legacy_import/reconversion.sql": {
        _(NAME, "_import_"): (13, "Shipped migration: table, index and trigger names that existing journals hold."),
        _("'", NAME.capitalize(), " import "): (2, "Shipped migration: trigger messages stored in existing journals' schema; only an internal error raises one, and trigger_message replaces it."),
    },
    "crates/quip-runtime/src/migration.rs": {
        _(".local/share/qwen-", NAME): (1, "Runtime directory the earlier install wrote; text a user sees names a path in it as earlier install runtime/<path>."),
        _('".qwen-', NAME, '"'): (1, "Configuration directory the earlier install wrote; text a user sees names a path in it as earlier install configuration/<path>."),
        _("QWEN_", NAME.upper(), "_HOME"): (1, "Variable the earlier launcher read for its runtime directory."),
        _("QWEN_", NAME.upper(), "_CONFIG_HOME"): (1, "Variable the earlier launcher read for its configuration directory."),
        _('"', NAME, '"'): (1, "Agent folder inside the earlier install's runtime directory; text a user sees names a path in it as earlier install/<path>."),
        _("qwen-", NAME, ":"): (1, "Source identity prefix that import journals hold; shown_source_identity replaces it before anything shows an identity."),
        _("strapon:qwen-", NAME, "-source:v1"): (1, "Hash domain of stored source identities."),
        _(NAME, "-file:"): (1, "Source identity prefix of client-sent session files that journals hold; shown_source_identity replaces it before anything shows an identity."),
    },
    "crates/quip-runtime/src/service/legacy/mod.rs": {
        _("dev.qwen-", NAME, ".omlx"): (1, "Launch agent label the earlier install registered with launchd."),
    },
    "crates/quip-runtime/src/service/legacy/registration.rs": {
        _("QWEN_", NAME.upper(), "_HOME"): (1, "Variable name in the earlier install's launch agent plist."),
    },
}


def hits(line):
    for run in ALNUM.finditer(line):
        for word in WORDS.finditer(run.group()):
            if word.group().lower() in (NAME, NAME + "s"):
                yield run.start() + word.start()


def allowed(path, line, column):
    """Return the allowlisted literal of `path` that covers `column`, if any."""
    for literal in ALLOWED.get(path, ()):
        start = line.find(literal)
        while start != -1:
            if start <= column < start + len(literal):
                return literal
            start = line.find(literal, start + 1)
    return None


def main():
    listed = subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT, text=True)
    failures = []
    used = Counter()
    for path in sorted(filter(None, listed.split("\0"))):
        if any(True for _ in hits(path)):
            failures.append(f"{path}: the file name has the reference name")
        try:
            data = (ROOT / path).read_bytes()
        except FileNotFoundError:
            continue
        if b"\0" in data:
            continue
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            continue
        for number, line in enumerate(text.split("\n"), 1):
            for column in hits(line):
                literal = allowed(path, line, column)
                if literal is None:
                    failures.append(f"{path}:{number}: {line.strip()[:160]}")
                    continue
                used[(path, literal)] += 1
                if path.endswith(".rs") and not RUST_SITE.fullmatch(line):
                    failures.append(
                        f"{path}:{number}: allowlisted {literal!r} outside a one-line "
                        f"constant or a serde rename: {line.strip()[:120]}"
                    )
    for path, literals in sorted(ALLOWED.items()):
        for literal, (expected, _reason) in literals.items():
            found = used[(path, literal)]
            if found == 0:
                failures.append(f"{path}: allowlisted {literal!r}, but nothing in it needs it")
            elif found != expected:
                failures.append(
                    f"{path}: allowlisted {literal!r} occurs {found} time(s), "
                    f"but the allowlist expects {expected}"
                )
    if failures:
        print("\n".join(failures), file=sys.stderr)
        print(f"{len(failures)} problem(s); see scripts/check-reference-name.py", file=sys.stderr)
        return 1
    print("reference name check passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
