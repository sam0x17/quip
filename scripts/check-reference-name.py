#!/usr/bin/env python3
"""Fail when a tracked text file names the reference agent outside the allowlist.

Every file `git ls-files` lists is read, except binary ones. Each run of letters and
digits is split at camelCase boundaries, keeping a plural such as `IDs` or `APIs` whole,
and a word that equals the reference agent's two-letter name, or that name with an `s`
for its plural or possessive, ignoring case, is reported as `path:line` unless it lies
inside a literal that the allowlist names for that exact file. An allowlisted literal that no
longer covers any occurrence is reported too, so the allowlist cannot outlive its need.
"""

import re
import subprocess
import sys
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


# Literals that code reads or writes as they are, by exact file. Each allows every
# occurrence of that literal in that file and nothing else.
ALLOWED = {
    "crates/quip-types/src/compat.rs": {
        _(NAME.upper(), "_CODING_AGENT_DIR"): "Variable another coding agent reads for its configuration directory; Quip reads it to find that directory.",
        _(".", NAME, "/agent"): "That agent's default configuration directory under the home directory.",
        _('"', ".", NAME, '"'): "That agent's project configuration directory, read for prompts and system files.",
    },
    "crates/quip-types/src/message.rs": {
        _(NAME, "-v3"): "The source_format journals keep for entries imported from version 3 session files.",
    },
    "crates/quip-types/src/journal.rs": {
        _(NAME, "_import_published"): "The journal event's serialized name; existing journals hold it.",
    },
    "crates/quip-types/src/transfer.rs": {
        _(NAME, "_v3"): "The SessionImportFormat value on the daemon wire.",
    },
    "crates/quip-store/src/transfer.rs": {
        _(NAME, "_revisions"): "Count field name in written export files.",
        _(NAME, "_entries"): "Count field name in written export files.",
        _(NAME, "_branches"): "Count field name in written export files.",
        _(NAME, "_revision"): "Record type name in written export files.",
        _(NAME, "_entry"): "Record type name in written export files.",
        _(NAME, "_branch"): "Record type name in written export files.",
    },
    "crates/quip-store/src/legacy_import.rs": {
        _(NAME, "_import_"): "Table names of the shipped import schema, which existing journals hold.",
        _("reconvert-", NAME, ":"): "Hash domain of reconversion requests; stored receipts hold its hashes.",
    },
    "crates/quip-store/src/legacy_import/schema.sql": {
        _(NAME, "_import_"): "Shipped migration: table, index and trigger names that existing journals hold.",
        _("'", NAME.capitalize(), " import "): "Shipped migration: trigger messages stored in existing journals' schema.",
    },
    "crates/quip-store/src/legacy_import/reconversion.sql": {
        _(NAME, "_import_"): "Shipped migration: table, index and trigger names that existing journals hold.",
        _("'", NAME.capitalize(), " import "): "Shipped migration: trigger messages stored in existing journals' schema.",
    },
    "crates/quip-runtime/src/migration.rs": {
        _(".local/share/qwen-", NAME): "Runtime directory the earlier install wrote.",
        _('".qwen-', NAME, '"'): "Configuration directory the earlier install wrote.",
        _("QWEN_", NAME.upper(), "_HOME"): "Variable the earlier launcher read for its runtime directory.",
        _("QWEN_", NAME.upper(), "_CONFIG_HOME"): "Variable the earlier launcher read for its configuration directory.",
        _('"', NAME, '"'): "Agent folder inside the earlier install's runtime directory.",
        _("qwen-", NAME, ":"): "Source identity prefix that import journals hold.",
        _("strapon:qwen-", NAME, "-source:v1"): "Hash domain of stored source identities.",
        _(NAME, "-file:"): "Source identity prefix of client-sent session files that journals hold.",
    },
    "crates/quip-runtime/src/service/legacy/mod.rs": {
        _("dev.qwen-", NAME, ".omlx"): "Launch agent label the earlier install registered with launchd.",
    },
    "crates/quip-runtime/src/service/legacy/registration.rs": {
        _("QWEN_", NAME.upper(), "_HOME"): "Variable name in the earlier install's launch agent plist.",
    },
    "crates/quip-runtime/src/engine/omlx/provision/pins.rs": {
        _("Py", NAME.upper()): "The Python Package Index, whose name splits into Py and the reference name.",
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
    used = set()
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
                else:
                    used.add((path, literal))
    for path, literals in sorted(ALLOWED.items()):
        for literal in literals:
            if (path, literal) not in used:
                failures.append(f"{path}: allowlisted {literal!r}, but nothing in it needs it")
    if failures:
        print("\n".join(failures), file=sys.stderr)
        print(f"{len(failures)} problem(s); see scripts/check-reference-name.py", file=sys.stderr)
        return 1
    print("reference name check passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
