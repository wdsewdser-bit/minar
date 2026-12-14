import importlib.util
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest
from contextlib import closing

spec = importlib.util.spec_from_file_location('replay_export', Path(__file__).with_name('export-replay-fixture.py'))
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


class Scrubbing(unittest.TestCase):
    def test_nested_secrets_keep_json_types_and_ordinary_metrics(self):
        scrub = mod.Scrubber()
        data = {'headers': {'Authorization': 'Bearer x.y', 'Cookie': ['a=abc', 'b=def']},
                'apiKey': 'dummy-value', 'key_suffix': 'dont-show', 'client_secret': 5412, 'input_tokens': 8, 'blake3': '123',
                'output': json.dumps({'email': 'someone@example.test', 'output': 'ok\r\n'})}
        result = scrub.value(data)
        self.assertEqual(result, {'headers': {'Authorization': mod.REDACTED, 'Cookie': [mod.REDACTED] * 2},
                                  'apiKey': mod.REDACTED, 'key_suffix': mod.REDACTED, 'client_secret': 0, 'input_tokens': 8, 'blake3': '123',
                                  'output': json.dumps({'email': mod.REDACTED, 'output': 'ok\r\n'}, separators=(',', ':'))})
        self.assertEqual(scrub.value({'a@example.test': 1, 'b@example.test': 2}), {mod.REDACTED: 1, mod.REDACTED + '-2': 2})

    def test_headers_env_credentials_and_inline_media_in_text(self):
        scrub = mod.Scrubber()
        text = ('Authorization: Bearer random.value\nCookie: first=x; second=y\n'
                'OPENAI_API_KEY="hello-123" ?access_token=my-value&keep=yes Bearer short!\n'
                'sk-test-example-12345678 me@example.test https://user:password@example.test\n'
                '-----BEGIN PRIVATE KEY-----\nsecret-material\n-----END PRIVATE KEY-----\n'
                'data:image/png;base64,QUJDRA==')
        clean = scrub.text(text)
        for value in ('random.value', 'first=x', 'second=y', 'hello-123', 'my-value', 'Bearer short',
                      'sk-test-example-12345678', 'me@example.test', 'user:password', 'secret-material', 'QUJDRA=='):
            self.assertNotIn(value, clean)
        self.assertIn('&keep=yes', clean)
        self.assertIn('https://[REDACTED]@example.test', clean)
        self.assertEqual(scrub.text('Cookie: name="secret 1"; second=secret2\nnext line'), 'Cookie: [REDACTED]\nnext line')
        self.assertEqual(scrub.text('https://private-userinfo@internal/'), 'https://[REDACTED]@internal/')

    def test_workspace_containment_not_prefix_and_no_relative_false_positive(self):
        scrub = mod.Scrubber(r'D:\Repo Name')
        for path in (r'd:\repo name\src\a.rs', 'D:/Repo Name', 'file:///D:/Repo%20Name/a', 'src/a.rs'):
            self.assertEqual(scrub.value(path, 'path'), path)
        for path in (r'D:\Repo Name copy\a', r'D:\Repo Name\..\elsewhere', r'\\pc\secret\a',
                     'file://pc/secret/a', '/outside/build', 'C:/External/Someone/test.txt'):
            self.assertEqual(scrub.value(path, 'path'), mod.OUTSIDE)
        prose = 'read "C:/Program Files/private/a" or /tmp/secret.txt:2 but keep src/a.rs, https://example.test/a and // comment'
        self.assertEqual(scrub.text(prose), 'read "[EXTERNAL_PATH]" or [EXTERNAL_PATH]:2 but keep src/a.rs, https://example.test/a and // comment')
        self.assertEqual(scrub.text('read "D:/Repo Name/file"'), 'read "D:/Repo Name/file"')
        self.assertEqual(scrub.text(r'open \\?\C:\External\private\x'), 'open [EXTERNAL_PATH]')
        self.assertEqual(mod.Scrubber('/var/project').value('/var/project/src/a.rs', 'path'), '/var/project/src/a.rs')

    def test_structured_read_still_contains_escaped_line_breaks(self):
        raw = json.dumps({'blake3': 'abc', 'content': 'one\r\nC:/elsewhere/x\r\ntwo', 'path': 'D:/Repo/a'})
        result = mod.Scrubber('D:/Repo').value(raw, 'output')
        self.assertIsInstance(result, str)
        self.assertIn(r'\r\n', result)
        self.assertEqual(json.loads(result), {'blake3': 'abc', 'content': 'one\r\n[EXTERNAL_PATH]\r\ntwo', 'path': 'D:/Repo/a'})

    def test_message_part_split_does_not_leak_private_values(self):
        events = [{'type': 'message.part', 'data': {'message_id': 'm1', 'kind': 'text', 'text': part}}
                  for part in ['open C:/Us', 'ers/private/test and a@exam', 'ple.test now']]
        mod.Scrubber().parts(events)
        self.assertEqual(len(events), 3)
        self.assertEqual(''.join(e['data']['text'] for e in events), 'open [EXTERNAL_PATH] and [REDACTED] now')


class Export(unittest.TestCase):
    def test_readonly_complete_stream_and_wire_sequences(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = Path(tmp) / 'test database.sqlite'
            with closing(sqlite3.connect(db)) as c:
                c.executescript('''CREATE TABLE stream(id); INSERT INTO stream VALUES ('ses_abc'), ('global');
                    CREATE TABLE session(id, workspace_id); INSERT INTO session VALUES ('ses_abc', 'w');
                    CREATE TABLE workspace(id, path_display); INSERT INTO workspace VALUES ('w', 'D:/repo');
                    CREATE TABLE event(gseq,event_id,stream_id,seq,type,event_version,at_ms,operation_id,run_id,payload_json);''')
                c.executemany('INSERT INTO event VALUES (?,?,?,?,?,?,?,?,?,?)', [
                    (9007199254740995, 'e2', 'ses_abc', 2, 'tool.state', 1, 100, 'op', 'r', '{"path":"C:/private/a"}'),
                    (9007199254740993, 'e1', 'ses_abc', 1, 'input.enqueued', 1, 99, None, None, '{"path":"D:/repo/a"}'),
                    (9007199254740994, 'ex', 'global', 1, 'server.started', 1, 99, None, None, '{}'),
                ])
                c.commit()
            with closing(mod.readonly(db)) as c:
                with self.assertRaises(sqlite3.OperationalError):
                    c.execute('DELETE FROM event')
                by_session = mod.export(c, session='ses_ab')
                self.assertEqual(by_session, mod.export(c, stream_id='ses_abc'))
                self.assertEqual([e['gseq'] for e in by_session['events']], ['9007199254740993', '9007199254740995'])
                self.assertEqual([e['data']['path'] for e in by_session['events']], ['D:/repo/a', mod.OUTSIDE])
                self.assertEqual(by_session['events'][1]['operation_id'], 'op')
                self.assertEqual(len(mod.export(c, stream_id='global')['events']), 1)
                with self.assertRaises(ValueError):
                    mod.export(c, session='ses_bad')


if __name__ == '__main__':
    unittest.main()
