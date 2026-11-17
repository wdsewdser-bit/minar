"""Export a complete Harness event stream, without contacting the running server."""

import argparse
from contextlib import closing
import json
import ntpath
import os
from pathlib import Path
import posixpath
import re
import sqlite3
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "web/test/fixtures/replay"
REDACTED = "[REDACTED]"
OUTSIDE = "[EXTERNAL_PATH]"
SECRET_NAME = (r"(?:[\w.-]*[_-])?(?:api[-_]?key|(?:access|refresh|id|auth|session|device|client|oauth)[-_]?token|"
               r"token|(?:client[-_]?)?secret|pass(?:word|phrase|wd)|private[-_]?key|authorization|"
               r"(?:set[-_]?)?cookies?|session[-_]?key|key[_-](?:suffix|prefix|last4))"
               r"(?:[_-](?:value|raw|suffix|prefix|last4))?")
SECRET_KEY = re.compile(SECRET_NAME, re.I)
EMAIL = re.compile(r"[\w.!#$%&'*+/=?^\x60{|}~-]+@[\w-]+(?:\.[\w-]+)+", re.I)
KNOWN = re.compile(
    r"-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----[\s\S]*?-----END (?:[A-Z0-9 ]+ )?PRIVATE KEY-----"
    r"|\b(?:sk-(?:ant-)?[A-Za-z0-9_-]{12,}|(?:gh[pousr]_|github_pat_|hf_|AIza|xox[baprs]-)[A-Za-z0-9_-]{12,}"
    r"|(?:AKIA|ASIA)[A-Z0-9]{16}|eyJ[\w-]+\.[\w-]+\.[\w-]+)\b", re.I)
USERINFO = re.compile(r"(?<=://)[^\s/@:]+:[^\s/@]+(?=@)")
HEADER = re.compile(r"(?im)\b((?:authorization|proxy-authorization|set-cookie|cookie)\s*:\s*)[^\r\n\"'\x60]+")
AUTH = re.compile(r"(?i)\b((?:bearer|basic)[ \t]+)[A-Za-z0-9._~+/-]+=*")
ASSIGN = re.compile(r"(?i)(?<![\w.-])(" + SECRET_NAME + r"[\"']?\s*[:=]\s*)(\"(?:\\.|[^\"\\])*\"|'[^'\r\n]*'|[^\s,;\"'\x60<>&)}\]]+)")
DATA_URI = re.compile(r"data:[\w.+/-]+(?:;[\w=.+-]+)*;base64,[A-Za-z0-9+/=_-]+", re.I)
# Detect standalone paths, not URLs, relative paths, regex escapes or closing tags.
# Quoted absolute paths may contain spaces. The unquoted variant ends at whitespace.
ABS = r"(?:file://(?:/[A-Za-z]:[/\\]|/|[^/\s]+/)|[A-Za-z]:[/\\]|\\{2}|//(?=[\w.-]+/)|/(?![/<>=*]))"
PATH = re.compile(
    r"(?P<q>[\"'\x60])(?P<quoted>" + ABS + r"[^\r\n\"'\x60<>]+)(?P=q)"
    r"|(?P<bare>(?<![\w:/\\.<%])" + ABS + r"(?:[?.][/\\])?[^\s\"'\x60<>,;|?*()\[\]{}]+)", re.I)
POSIX_FIELD = re.compile(r"(?i)(?:^|[_-])(?:path|cwd|dir|directory|root|file)(?:$|[_-])")


def path_info(value):
    if value.lower().startswith("file://"):
        uri = unquote(value[7:])
        value = uri[1:] if re.match(r"^/[A-Za-z]:/", uri) else uri if uri.startswith("/") else "//" + uri
    windows = bool(re.match(r"^(?:[A-Za-z]:[/\\]|[/\\]{2})", value))
    if windows:
        value = re.sub(r"^[/\\]{2}[?.][/\\](?:UNC[/\\])?", lambda m: "\\\\" if "UNC" in m[0].upper() else "", value, flags=re.I)
        return windows, ntpath.normcase(ntpath.normpath(value))
    return windows, posixpath.normpath(value)


class Scrubber:
    def __init__(self, workspace=None):
        self.workspace = path_info(workspace) if workspace and re.match(ABS, workspace, re.I) else None

    def safe_path(self, value):
        # :line[:column] and terminal punctuation are not part of the path.
        clean = re.sub(r"(?<=.):\d+(?::\d+)?$", "", value.rstrip(".:!"))
        kind, normalized = path_info(clean)
        sep = "\\" if kind else "/"
        if self.workspace and kind == self.workspace[0]:
            root = self.workspace[1]
            if normalized == root or normalized.startswith(root.rstrip(sep) + sep):
                return value
        return OUTSIDE + value[len(clean):]

    def paths(self, value, key):
        if POSIX_FIELD.search(key) and re.match(ABS, value, re.I) and not re.search(r"[\r\n\"'\x60]", value):
            return self.safe_path(value)
        # Use a single pass: an UNC path can begin like a C++/Rust comment.
        def replace(m):
            return m['q'] + self.safe_path(m['quoted']) + m['q'] if m['q'] else self.safe_path(m['bare'])
        return PATH.sub(replace, value)

    def text(self, value, key=""):
        value = USERINFO.sub(REDACTED, value)
        value = DATA_URI.sub(REDACTED, value)
        value = HEADER.sub(lambda m: m[1] + REDACTED, value)
        value = AUTH.sub(lambda m: m[1] + REDACTED, value)

        def assignment(m):
            v = m[2]
            quote = v[0] if v.startswith(('"', "'")) and v.endswith(v[0]) else ""
            if v in ("[REDACTED", "null", "true", "false", "None") or v.startswith(("$", "process.env.")):
                return m[0]
            return m[1] + quote + REDACTED + quote

        value = ASSIGN.sub(assignment, value)
        value = KNOWN.sub(REDACTED, EMAIL.sub(REDACTED, value))
        return self.paths(value, key)

    def value(self, value, key="", secret=False):
        secret = secret or bool(SECRET_KEY.fullmatch(key))
        if isinstance(value, dict):
            # Some payloads contain maps keyed by email/path. Keep each entry, even on collision.
            result = {}
            for k, v in value.items():
                base = self.text(k)
                name, n = base, 1
                while name in result:
                    n += 1
                    name = f"{base}-{n}"
                result[name] = self.value(v, k, secret)
            return result
        if isinstance(value, list):
            return [self.value(v, key, secret) for v in value]
        if isinstance(value, str):
            # Tool outputs and arguments can be JSON encoded *inside* a JSON string.
            # Retain the string layer (and the exact original text if nothing was changed).
            if value.lstrip().startswith(("{", "[")):
                try:
                    parsed = json.loads(value)
                except ValueError:
                    pass
                else:
                    clean = self.value(parsed, key, secret)
                    return value if clean == parsed else json.dumps(clean, ensure_ascii=False, separators=(",", ":"))
            return REDACTED if secret else self.text(value, key)
        if secret and isinstance(value, (int, float)) and not isinstance(value, bool):
            return type(value)(0)
        return value

    def parts(self, events):
        # An email, a credential or a path may straddle durable message.part fragments.
        # Apply replacements to the concatenated message, distributing edits back to
        # the original events (the replacement is owned by the first affected fragment).
        from difflib import SequenceMatcher
        groups = {}
        for e in events:
            d = e['data']
            if e['type'] == 'message.part' and isinstance(d.get('text'), str):
                groups.setdefault((d.get('message_id'), d.get('kind')), []).append(d)
        for ds in groups.values():
            texts = [d['text'] for d in ds]
            joined = ''.join(texts)
            clean = self.text(joined)
            if clean == joined:
                continue
            ends = []
            for t in texts:
                ends.append((ends[-1] if ends else 0) + len(t))
            pieces = [''] * len(ds)
            from bisect import bisect_right
            for op, lo, hi, start, stop in SequenceMatcher(None, joined, clean, autojunk=False).get_opcodes():
                index = min(bisect_right(ends, lo), len(ds) - 1)
                if op != 'equal':
                    pieces[index] += clean[start:stop]
                else:
                    while lo < hi:
                        end = min(hi, ends[index])
                        pieces[index] += joined[lo:end]
                        lo = end
                        index += 1
            for d, piece in zip(ds, pieces):
                d['text'] = piece


def readonly(db):
    conn = sqlite3.connect(db.resolve().as_uri() + "?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA query_only=ON")
    return conn


def export(conn, *, session=None, stream_id=None, workspace=None):
    if (session is None) == (stream_id is None):
        raise ValueError("specify exactly one of session or stream_id")
    if session is not None:
        # Prefixes are convenient, but must uniquely identify one session (no SQL globbing).
        if not re.fullmatch(r"ses_[0-9a-f]+", session):
            raise ValueError("expected a ses_… ID or hex prefix")
        rows = conn.execute("SELECT id FROM session WHERE substr(id,1,length(?))=? LIMIT 2", (session, session)).fetchall()
        if len(rows) != 1:
            raise ValueError("session is missing or its prefix is ambiguous")
        stream_id = rows[0]['id']
    if not conn.execute("SELECT 1 FROM stream WHERE id=?", (stream_id,)).fetchone():
        raise ValueError("unknown stream_id")
    if workspace is None:
        row = conn.execute("SELECT w.path_display FROM session s JOIN workspace w ON w.id=s.workspace_id WHERE s.id=?", (stream_id,)).fetchone()
        workspace = row['path_display'] if row else None
    scrub = Scrubber(workspace)
    events = []
    for row in conn.execute("""SELECT gseq,event_id,stream_id,seq,type,event_version,at_ms,operation_id,run_id,payload_json
                               FROM event WHERE stream_id=? ORDER BY seq""", (stream_id,)):
        event = dict(row)
        event['seq'], event['gseq'] = str(event['seq']), str(event['gseq'])
        event['data'] = json.loads(event.pop('payload_json'))
        events.append(event)
    scrub.parts(events)
    for e in events:
        # Parts have already been sanitized in context. A second pass on each
        # fragment could redact half of an otherwise valid workspace path.
        d = e['data']
        if e['type'] == 'message.part' and isinstance(d.get('text'), str):
            e['data'] = {**scrub.value({k: v for k, v in d.items() if k != 'text'}), 'text': d['text']}
        else:
            e['data'] = scrub.value(d)
    return {'version': 1, 'stream_id': stream_id, 'events': events}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument('--session', help='session id or unique ses_… prefix')
    target.add_argument('--stream-id', help='exact stream id')
    parser.add_argument('--db', type=Path, default=Path(os.environ.get('USERPROFILE', Path.home())) / '.harness/data/database.sqlite')
    parser.add_argument('--workspace', help='override the allowed workspace; otherwise read it from the session')
    parser.add_argument('--name', required=True, help='new fixture basename (without .json)')
    args = parser.parse_args()
    if not re.fullmatch(r'[a-z0-9][a-z0-9-]*', args.name):
        parser.error('use lowercase letters, digits or dashes for --name')
    try:
        with closing(readonly(args.db)) as conn:
            conn.execute('BEGIN')  # a consistent row/metadata view in a live WAL database
            fixture = export(conn, session=args.session, stream_id=args.stream_id, workspace=args.workspace)
        FIXTURES.mkdir(parents=True, exist_ok=True)
        dest = FIXTURES / (args.name + '.json')
        # Exclusive creation prevents silent replacement of the regression baseline.
        with dest.open('x', encoding='utf-8', newline='\n') as f:
            json.dump(fixture, f, ensure_ascii=False, indent=2, allow_nan=False)
            f.write('\n')
        print(f"{dest.relative_to(ROOT).as_posix()}: {len(fixture['events'])} events")
    except (ValueError, OSError, sqlite3.Error) as exc:
        parser.exit(1, f'export failed: {exc}\n')


if __name__ == '__main__':
    main()
