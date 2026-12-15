import json
import sqlite3
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))

from codex_app_reader import _item_hash
from codex_native_anchor import capture_native_anchor, NativeAnchorGap, SUPPORTED_VERSION

CHILD = "01a00000-0000-7000-8000-57bfdd8c9ab6"
TURN = "active-child-turn"


class NativeAnchorTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        (self.home / "sessions").mkdir()
        self.rollout = self.home / "sessions" / "own.jsonl"
        self.meta = {"type": "session_meta", "payload": {"id": CHILD, "cli_version": SUPPORTED_VERSION}}
        self.rollout.write_text(json.dumps(self.meta) + "\n", encoding="utf-8")
        state = sqlite3.connect(self.home / "state_5.sqlite")
        state.executescript("CREATE TABLE threads(id TEXT PRIMARY KEY,rollout_path TEXT,history_mode TEXT,cli_version TEXT,archived INTEGER);")
        state.execute("INSERT INTO threads VALUES(?,?,?,?,?)", (CHILD, str(self.rollout), "paginated", SUPPORTED_VERSION, 0))
        state.commit(); state.close()
        hist = sqlite3.connect(self.home / "thread_history_1.sqlite")
        hist.executescript("CREATE TABLE thread_turns(thread_id TEXT,turn_id TEXT,status TEXT,rollout_ordinal INTEGER); CREATE TABLE thread_items(thread_id TEXT,turn_id TEXT,item_id TEXT,item_json TEXT,updated_at_ordinal INTEGER,rollout_ordinal INTEGER); CREATE TABLE thread_history_projection_state(thread_id TEXT,next_rollout_byte_offset INTEGER,next_rollout_ordinal INTEGER);")
        hist.execute("INSERT INTO thread_turns VALUES(?,?,?,?)", (CHILD, TURN, "inProgress", 1))
        hist.execute("INSERT INTO thread_history_projection_state VALUES(?,?,?)", (CHILD, self.rollout.stat().st_size, 10))
        hist.commit(); hist.close()

    def edit(self, sql, params=(), *, state=False):
        db = sqlite3.connect(self.home / ("state_5.sqlite" if state else "thread_history_1.sqlite"))
        db.execute(sql, params); db.commit(); db.close()

    def read(self, **kwargs):
        return capture_native_anchor(self.home, CHILD, expected_turn_id=TURN,
                                     deadline_utc=kwargs.get("deadline", datetime.now(timezone.utc)+timedelta(seconds=1.5)))

    def item(self, item, *, turn=TURN, ordinal=2, thread=CHILD):
        self.edit("INSERT INTO thread_items VALUES(?,?,?,?,?,?)", (thread, turn, item["id"], json.dumps(item, ensure_ascii=False), ordinal, ordinal))

    def test_first_turn_empty_exact_map(self):
        self.assertEqual(self.read(), {"turn_id": TURN, "turn_status": "inProgress", "item_hashes": {}})

    def test_fork_prefix_and_full_active_sdk_items(self):
        self.meta["payload"]["history_base"] = {"rollout_id": "01a00000-0000-7000-8000-fa3579d73187", "end_ordinal_exclusive": 123}
        self.rollout.write_text(json.dumps(self.meta) + "\n", encoding="utf-8")
        self.edit("UPDATE thread_history_projection_state SET next_rollout_byte_offset=?", (self.rollout.stat().st_size,))
        inherited = {"id": "old-parent-item", "type": "agentMessage", "text": "parent"}
        self.item(inherited, turn="prior-parent-turn")
        full = {"id": "item-65", "type": "userMessage", "clientId": None,
                "content": [{"type": "text", "text": "Ёж 🐈" * 4000, "textElements": []}]}
        self.item(full)
        self.assertEqual(self.read()["item_hashes"], {full["id"]: _item_hash(full)})

    def test_changed_full_field_changes_hash(self):
        item = {"id": "canonical-sdk-id", "type": "agentMessage", "text": "a", "phase": "commentary"}
        self.item(item)
        before = self.read()["item_hashes"]
        item["phase"] = "final_answer"
        self.edit("UPDATE thread_items SET item_json=?", (json.dumps(item),))
        self.assertNotEqual(self.read()["item_hashes"], before)

    def test_wrong_turn_and_terminal_reject(self):
        for turn, status in [("wrong", "inProgress"), (TURN, "completed")]:
            self.edit("UPDATE thread_turns SET turn_id=?,status=?", (turn, status))
            with self.assertRaises(NativeAnchorGap): self.read()

    def test_projection_lag_reject(self):
        self.edit("UPDATE thread_history_projection_state SET next_rollout_byte_offset=0")
        with self.assertRaises(NativeAnchorGap): self.read()

    def test_legacy_and_version_reject(self):
        for mode, version in [("legacy", SUPPORTED_VERSION), ("paginated", "0.160.0")]:
            self.edit("UPDATE threads SET history_mode=?,cli_version=?", (mode, version), state=True)
            with self.assertRaises(NativeAnchorGap): self.read()

    def test_identity_metadata_reject(self):
        self.meta["payload"]["id"] = "other"
        self.rollout.write_text(json.dumps(self.meta) + "\n", encoding="utf-8")
        with self.assertRaises(NativeAnchorGap): self.read()

    def test_duplicate_and_bad_json_id_reject(self):
        item = {"id": "item-1", "type": "contextCompaction"}
        self.item(item); self.item(item)
        with self.assertRaises(NativeAnchorGap): self.read()
        self.edit("DELETE FROM thread_items")
        self.item(item)
        self.edit("UPDATE thread_items SET item_id='wrong'")
        with self.assertRaises(NativeAnchorGap): self.read()

    def test_post_projection_item_reject(self):
        self.item({"id": "item-1", "type": "contextCompaction"}, ordinal=10)
        with self.assertRaises(NativeAnchorGap): self.read()

    def test_expired_budget_reject(self):
        with self.assertRaises(NativeAnchorGap): self.read(deadline=datetime.now(timezone.utc))

    def test_utf8_item_bytes_above_cap_reject(self):
        item = {"id": "large-unicode", "type": "agentMessage", "text": "🐈" * 600000}
        raw = json.dumps(item, ensure_ascii=False)
        self.assertLess(len(raw), 2 * 1024 * 1024)
        self.assertGreater(len(raw.encode("utf-8")), 2 * 1024 * 1024)
        self.item(item)
        with self.assertRaisesRegex(NativeAnchorGap, "native_anchor_item_limit"):
            self.read()

    def test_malformed_metadata_shapes_are_fixed_gaps(self):
        for meta in ([], {"type": "session_meta", "payload": []}):
            self.rollout.write_text(json.dumps(meta) + "\n", encoding="utf-8")
            with self.assertRaisesRegex(NativeAnchorGap, "native_anchor_metadata"):
                self.read()

    def test_row_count_bound_rejects_extra_item(self):
        for number in range(2):
            self.item({"id": "item-" + str(number), "type": "agentMessage", "text": "ok"})
        with patch("codex_native_anchor.MAX_ITEMS", 1):
            with self.assertRaisesRegex(NativeAnchorGap, "native_anchor_item_limit"):
                self.read()

    def test_total_utf8_bytes_bound_rejects_aggregate(self):
        for number in range(2):
            self.item({"id": "item-" + str(number), "type": "agentMessage", "text": "Ё" * 40})
        with patch("codex_native_anchor.MAX_TOTAL_BYTES", 200):
            with self.assertRaisesRegex(NativeAnchorGap, "native_anchor_item_limit"):
                self.read()

    def test_reads_preserve_bytes_and_create_zero_processes(self):
        paths = [self.home / "state_5.sqlite", self.home / "thread_history_1.sqlite", self.rollout]
        before = [p.read_bytes() for p in paths]
        with patch("subprocess.Popen", side_effect=AssertionError("process forbidden")):
            self.read()
        self.assertEqual([p.read_bytes() for p in paths], before)

    def test_file_change_during_hash_reject(self):
        item = {"id": "item-1", "type": "contextCompaction"}
        self.item(item)
        def append(value):
            with self.rollout.open("ab") as out: out.write(b"{}\n")
            return _item_hash(value)
        with patch("codex_native_anchor._item_hash", side_effect=append):
            with self.assertRaises(NativeAnchorGap): self.read()


if __name__ == "__main__":
    unittest.main()
