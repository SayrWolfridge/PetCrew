from pathlib import Path
import sys, unittest
sys.path.insert(0, str(Path(__file__).parents[1] / 'scripts'))
from notice_continuation import NOTICE_CONTINUATION, continuation_guard
from return_journal import ReturnDispatcher
from test_source_pickup import SourcePickupTests, SOURCE, OTHER_SOURCE


class NoticeContinuationTests(unittest.TestCase):
    def fixture(self):
        fixture = SourcePickupTests()
        fixture.setUp()
        self.addCleanup(fixture.tearDown)
        return fixture

    def test_short_signal_and_pickup_contract(self):
        fixture = self.fixture()
        fixture._record(1)
        notice = fixture._notice()
        plan = dict(source_id=SOURCE, notice_id=notice['notice_id'])
        prompt = ReturnDispatcher._source_notice_prompt(plan)
        self.assertIn(SOURCE, prompt)
        self.assertIn(notice['notice_id'], prompt)
        self.assertIn("relay_consume_notice", prompt)
        self.assertLess(len(prompt), 240)
        self.assertNotIn(NOTICE_CONTINUATION, prompt)
        self.assertEqual(prompt, ReturnDispatcher._source_notice_prompt(
            dict(plan, receipts=[{"provider": "cowork"}])))
        result = fixture.pickup.consume_notice(SOURCE, notice['notice_id'])
        text = result['continuation']['instruction']
        for required in ("relay_list_returns", "exact read token", "manual reconciliation",
                         "fresh resolution_token",
                         "relay_resolve_notice", NOTICE_CONTINUATION):
            self.assertIn(required, text)
        self.assertNotIn("cowork_read_return", text)
        self.assertIn("returns", fixture.pickup.list_returns(SOURCE))

    def test_legacy_empty_list_supplies_continuation_without_creating_journal(self):
        fixture = self.fixture()
        result = fixture.pickup.list_returns(SOURCE)
        self.assertEqual(result['returns'], [])
        self.assertEqual(result['continuation'], continuation_guard())
        self.assertIsNone(fixture.journal.source_wake_snapshot(SOURCE))

    def test_old_closed_notice_and_empty_list_keep_original_assignment_open(self):
        fixture = self.fixture()
        record = fixture._record(1)
        notice = fixture._notice()
        listed = fixture.pickup.list_returns(SOURCE)
        fixture.journal.update_source_wake(SOURCE, 'acknowledge_receipt', {
            key: getattr(record, key) for key in
            ('provider', 'completion_id', 'binding_generation', 'job_id')
        }, verified=True)
        # Re-list after acceptance so resolution uses the actual current snapshot.
        listed = fixture.pickup.list_returns(SOURCE)
        self.assertTrue(fixture.pickup.resolve_notice(
            SOURCE, notice['notice_id'], listed['resolution_token'])['resolved'])
        before = fixture._bytes()
        result = fixture.pickup.consume_notice(SOURCE, notice['notice_id'])
        empty = fixture.pickup.list_returns(SOURCE)
        self.assertEqual(result['status'], 'already_closed')
        self.assertEqual(empty['returns'], [])
        for response in (result, empty):
            self.assertEqual(response['continuation']['scope'], 'notification_branch')
            self.assertEqual(response['continuation']['project_completion'], 'not_assessed')
            self.assertIn('Continue its next available authorized action',
                          response['continuation']['instruction'])
        self.assertEqual(fixture._bytes(), before)

    def test_existing_pending_receipt_and_exact_token_remain_available(self):
        fixture = self.fixture()
        record = fixture._record(1)
        notice = fixture._notice()
        result = fixture.pickup.list_returns(SOURCE)
        self.assertEqual(result['returns'][0]['job_id'], record.job_id)
        self.assertEqual(len(result['resolution_token']), 64)
        self.assertEqual(result['notice']['notice_id'], notice['notice_id'])
        self.assertEqual(result['continuation'], continuation_guard())

    def test_foreign_notice_still_fails_closed(self):
        fixture = self.fixture()
        fixture._record(1)
        notice = fixture._notice()
        with self.assertRaises(RuntimeError):
            fixture.pickup.consume_notice(OTHER_SOURCE, notice['notice_id'])

    def test_guard_is_independent_and_preserves_genuine_wait_and_quiet_branch(self):
        one = continuation_guard()
        one['scope'] = 'mutated'
        self.assertEqual(continuation_guard()['scope'], 'notification_branch')
        self.assertIn('future worker event or user-only gate', NOTICE_CONTINUATION)
        self.assertIn('sole work for this turn', NOTICE_CONTINUATION)
        self.assertIn('current incoming user message', NOTICE_CONTINUATION)


if __name__ == '__main__':
    unittest.main()
