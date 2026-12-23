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
        self.assertEqual({name for name, _, _ in cases},
                         {*smoke['DAILY'], *smoke['SUMMARY'], *smoke['TRENDS'], *smoke['RECORDS']})
        self.assertEqual({label for name, label, _ in cases if name == 'daily'},
                         {'1d', '7d', '30d', '92d'})
        self.assertEqual({label for name, label, _ in cases if name == 'health_summary'},
                         {'1d', '7d', '30d'})
        self.assertEqual({label for name, label, _ in cases if name == 'health_trends'},
                         {'7d', '14d', '30d'})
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

    def test_health_summary_coverage_and_errors(self):
        client = Mock()
        args = dict(start_date='2026-10-08', end_date='2026-10-09')
        summary = {
            'requested_days': 2,
            'requested_metrics': ['steps', 'heart_rate'],
            'metrics': {
                'steps': dict(status='ok', requested_days=2, observed_days=0, missing_days=2,
                              error=None, summary=None),
                'heart_rate': dict(status='permission_denied', requested_days=2,
                                   observed_days=None, missing_days=None,
                                   error='PERMISSION_DENIED: missing scope', summary=None),
            },
            'days': [
                dict(date='2026-10-08', complete=True, steps=None),
                dict(date='2026-10-09', complete=False, steps=None),
            ],
        }
        client.call.return_value = summary
        self.assertFalse(probe(client, 'health_summary', args))
        summary['metrics']['steps'].update(observed_days=1, missing_days=1)
        self.assertTrue(probe(client, 'health_summary', args))
        summary['metrics']['heart_rate'].update(status='error', error='TEMPORARY_FAILURE: retry')
        with self.assertRaises(smoke['SmokeFailure']):
            probe(client, 'health_summary', args)

    def test_health_trends_periods_and_errors(self):
        client = Mock()
        args = dict(window_days=7, end_date='2026-10-08')
        empty_stats = dict(observed_days=0, missing_days=7, missing_rate=1.0,
                           mean=None, median=None, min=None, max=None)
        days = [dict(date=f'2026-10-0{i}', value=None, rolling_mean_7d=None) for i in range(2, 9)]
        trends = {
            'window_days': 7,
            'previous_period': dict(start_date='2026-09-25', end_date='2026-10-01'),
            'current_period': dict(start_date='2026-10-02', end_date='2026-10-08'),
            'requested_metrics': ['steps', 'heart_rate'],
            'metrics': {
                'steps': dict(status='ok', error=None,
                              series=dict(steps=dict(current=dict(empty_stats),
                                                     previous=dict(empty_stats),
                                                     change=None, percent_change=None, days=days))),
                'heart_rate': dict(status='permission_denied', error='PERMISSION_DENIED: missing',
                                   series=None),
            },
        }
        client.call.return_value = trends
        self.assertFalse(probe(client, 'health_trends', args))
        trends['metrics']['steps']['series']['steps']['current'].update(observed_days=1, missing_days=6)
        self.assertTrue(probe(client, 'health_trends', args))
        trends['metrics']['heart_rate'].update(status='error', error='TEMPORARY_FAILURE: retry')
        with self.assertRaises(smoke['SmokeFailure']):
            probe(client, 'health_trends', args)


if __name__ == '__main__':
    unittest.main()
