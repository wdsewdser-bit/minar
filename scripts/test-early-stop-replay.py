"""Offline readonly extraction regression; run python -I scripts/test-early-stop-replay.py."""
import gzip
import json
import pathlib
import runpy
import sqlite3
import tempfile
import unittest

extract = runpy.run_path(str(pathlib.Path(__file__).with_name('early-stop-replay.py')))['extract']


class ReplayTest(unittest.TestCase):
    def test_terminal_text_ignores_synthetic_notes_and_failed_turns(self):
        with tempfile.TemporaryDirectory(prefix='harness-early-replay-test-') as root:
            database = pathlib.Path(root) / 'database.sqlite'
            con = sqlite3.connect(database)
            con.executescript('CREATE TABLE event(gseq INTEGER,stream_id TEXT,run_id TEXT,type TEXT,payload_json TEXT); CREATE TABLE blob(hash TEXT,storage TEXT,inline_data BLOB,relpath TEXT,byte_len INTEGER);')
            def message(seq, role, block_type, text, packed_file=False):
                key = str(seq)
                body = json.dumps({'blocks': [{'type': block_type, 'text': text}]}).encode()
                if packed_file:
                    (database.parent / key).write_bytes(gzip.compress(body))
                    con.execute('INSERT INTO blob VALUES (?,?,NULL,?,?)', (key, 'file', key, len(body)))
                else:
                    con.execute('INSERT INTO blob VALUES (?,?,?,NULL,?)', (key, 'inline', body, len(body)))
                con.execute('INSERT INTO event VALUES (?,?,?,?,?)', (seq, 'session1', 'run1', 'message.finalized', json.dumps({'role': role, 'content_ref': {'blake3': key}})))
            message(1, 'user', 'text', 'fix and test')
            message(2, 'user', 'harness_note', 'trusted prefetch')
            message(3, 'assistant', 'text', 'intermediate')
            message(4, 'assistant', 'text', 'remaining steps, ' * 50, packed_file=True)
            con.execute('INSERT INTO event VALUES (5,?,?,?,?)', ('session1', 'run1', 'run.finished', '{"status":"succeeded"}'))
            con.execute('INSERT INTO event VALUES (6,?,?,?,?)', ('session1', 'run2', 'run.finished', '{"status":"cancelled"}'))
            con.commit()
            before = database.read_bytes()
            rows, skipped = extract(database, 50)
            self.assertEqual(skipped, 1)
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]['user_text'], 'fix and test')
            self.assertEqual(rows[0]['assistant_text'], 'remaining steps, ' * 50)
            self.assertEqual(database.read_bytes(), before)
            con.close()


if __name__ == '__main__':
    unittest.main()
