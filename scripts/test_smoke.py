"""Exercise live-mode checks without an account or network."""
import runpy
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest.mock import Mock

smoke = runpy.run_path(str(Path(__file__).with_name('smoke-test.py')))
probe = smoke['probe']


class SmokeTests(unittest.TestCase):
    def test_windows(self):
        cases = list(smoke['cases'](datetime(2026, 10, 9, tzinfo=timezone.utc)))
        self.assertEqual({name for name, _, _ in cases}, {*smoke['DAILY'], *smoke['RECORDS']})
        self.assertEqual({label for name, label, _ in cases if name == 'daily'},
                         {'1d', '7d', '30d', '92d'})
        self.assertEqual({args['metric'] for name, _, args in cases if name == 'body'},
                         {'weight', 'height', 'body_fat'})

    def test_missing_is_not_zero(self):
        client = Mock()
        day = dict(date='2026-10-09', steps=None, presence='no_observation', complete=False)
        client.call.return_value = {'days': [day]}
        args = dict(start_date=day['date'], end_date=day['date'])
        self.assertFalse(probe(client, 'daily', args))
        day.update(steps=0, presence='true_zero')
        self.assertTrue(probe(client, 'daily', args))
        day.update(complete=True)
        with self.assertRaises(smoke['SmokeFailure']):
            probe(client, 'daily', args)

    def test_cursor_preserves_query(self):
        client = Mock()
        args = dict(start_date='2026-10-08', end_date='2026-10-09', reconciled=True)
        client.call.side_effect = [dict(records=[], has_more=True, next_page_token='sample'),
                                   dict(records=[{}], has_more=False)]
        self.assertTrue(probe(client, 'sleep', args))
        client.call.assert_called_with('sleep', dict(args, page_token='sample'))


if __name__ == '__main__':
    unittest.main()
