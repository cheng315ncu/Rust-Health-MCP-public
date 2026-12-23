#!/usr/bin/env python3
"""Check a built health-mcp binary. Never print response bodies or exception text."""
import argparse
import http.client
import json
import os
import re
import select
import subprocess
import tempfile
import threading
from datetime import datetime, timedelta, timezone

from jsonschema import Draft202012Validator

DAILY = ('daily', 'daily_activity', 'daily_heart_rate')
SUMMARY = ('health_summary',)
TRENDS = ('health_trends',)
RECORDS = ('sleep', 'exercise', 'daily_spo2', 'body', 'heart_rate')
ERRORS = ('UNAUTHORIZED', 'INVALID_GRANT', 'PERMISSION_DENIED', 'INVALID_REQUEST',
          'TEMPORARY_FAILURE', 'ACCOUNT_NOT_LINKED', 'INVALID_RESPONSE')


class SmokeFailure(Exception):
    pass


def check(condition, reason):
    if not condition:
        raise SmokeFailure(reason)


class MCP:
    def __init__(self, port):
        self.port = port
        self.headers = {'Content-Type': 'application/json',
                        'Accept': 'application/json, text/event-stream'}
        self.seq = 0
        info = self.rpc('initialize', {
            'protocolVersion': '2025-11-25', 'capabilities': {},
            'clientInfo': {'name': 'health-smoke', 'version': '1'}})
        self.headers['MCP-Protocol-Version'] = info['protocolVersion']
        self.rpc('notifications/initialized', {})
        tools = self.rpc('tools/list', {})['tools']
        expected = {'status', *DAILY, *SUMMARY, *TRENDS, *RECORDS}
        check(len(tools) == len(expected) and {t['name'] for t in tools} == expected,
              'tool inventory')
        self.validators = {}
        for tool in tools:
            for schema in (tool['inputSchema'], tool['outputSchema']):
                Draft202012Validator.check_schema(schema)
            self.validators[tool['name']] = Draft202012Validator(tool['outputSchema'])

    def rpc(self, method, params):
        msg = {'jsonrpc': '2.0', 'method': method, 'params': params}
        if method != 'notifications/initialized':
            self.seq += 1
            msg['id'] = self.seq
        conn = http.client.HTTPConnection('127.0.0.1', self.port, timeout=210)
        try:
            conn.request('POST', '/mcp', json.dumps(msg), self.headers)
            with conn.getresponse() as response:
                if 'id' not in msg:
                    check(response.status == 202, 'notification')
                    return
                check(response.status == 200, 'HTTP status')
                if method == 'initialize' and response.getheader('Mcp-Session-Id'):
                    self.headers['Mcp-Session-Id'] = response.getheader('Mcp-Session-Id')
                if response.headers.get_content_type() == 'text/event-stream':
                    for line in response:
                        if line.startswith(b'data:') and line[5:].strip():
                            reply = json.loads(line[5:])
                            if reply.get('id') == self.seq:
                                break
                    else:
                        raise RuntimeError('missing SSE reply')
                else:
                    reply = json.load(response)
                check(reply['id'] == self.seq, 'response id')
                return reply['result']
        finally:
            conn.close()

    def call(self, name, args):
        result = self.rpc('tools/call', {'name': name, 'arguments': args})
        text = result['content'][0]['text']
        if result.get('isError'):
            raise SmokeFailure(next((e for e in ERRORS if e in text), 'tool error'))
        data = result['structuredContent']
        self.validators[name].validate(data)
        check(json.loads(text) == data, 'text mismatch')
        return data


def cases(now):
    today = now.astimezone().date()
    yesterday = str(today - timedelta(days=1))
    for w in (7, 14, 30):
        yield 'health_trends', f'{w}d', {'window_days': w, 'end_date': yesterday}
    for n in (1, 7, 30, 92):
        dates = {'start_date': str(today - timedelta(days=n - 1)), 'end_date': str(today)}
        for name in DAILY:
            yield name, f'{n}d', dates
        if n <= 31:
            for name in SUMMARY:
                yield name, f'{n}d', dates
        for name in RECORDS:
            if name == 'heart_rate' and n > 7:
                continue
            interval = dates if name != 'heart_rate' else {
                'start_time': (now - timedelta(days=n)).isoformat(), 'end_time': now.isoformat()}
            for metric in (('weight', 'height', 'body_fat') if name == 'body' else (None,)):
                for reconciled in (False, True):
                    args = dict(interval, reconciled=reconciled)
                    if metric:
                        args['metric'] = metric
                    yield name, f'{n}d {metric or ""} {"merged" if reconciled else "raw"}', args


def probe(client, name, args):
    data = client.call(name, args)
    if name in DAILY:
        date = datetime.fromisoformat(args['start_date']).date()
        for day in data['days']:
            check(day['date'] == str(date), 'date alignment')
            check(day['complete'] == (str(date) != args['end_date']), 'completion flag')
            if name == 'daily':
                expected = {None: 'no_observation', 0: 'true_zero'}.get(day['steps'], 'observed')
                check(day['presence'] == expected, 'step presence')
            date += timedelta(days=1)
        check(str(date - timedelta(days=1)) == args['end_date'], 'coverage')
        return any(value is not None for day in data['days'] for key, value in day.items()
                   if key not in ('date', 'complete', 'presence'))
    if name in SUMMARY:
        date = datetime.fromisoformat(args['start_date']).date()
        check(len(data['days']) == data['requested_days'], 'requested day count')
        for day in data['days']:
            check(day['date'] == str(date), 'date alignment')
            check(day['complete'] == (str(date) != args['end_date']), 'completion flag')
            date += timedelta(days=1)
        check(str(date - timedelta(days=1)) == args['end_date'], 'coverage')
        for metric in data['requested_metrics']:
            report = data['metrics'].get(metric)
            check(report is not None, 'missing metric report')
            check(report['requested_days'] == data['requested_days'], 'metric day count')
            if report['status'] == 'ok':
                check(report['observed_days'] + report['missing_days'] == report['requested_days'],
                      'metric coverage')
                check(report['error'] is None, 'unexpected metric error')
            else:
                check(report['observed_days'] is None and report['missing_days'] is None,
                      'failed metric counts')
                check(bool(report['error']), 'missing metric error')
                if report['status'] == 'error':
                    raise SmokeFailure(next((e for e in ERRORS if e in report['error']),
                                            'metric error'))
        return any(report['status'] == 'ok' and report['observed_days'] > 0
                   for report in data['metrics'].values())
    if name in TRENDS:
        window = args['window_days']
        check(data['window_days'] == window, 'window days')
        for period in ('previous_period', 'current_period'):
            p = data[period]
            p_start = datetime.fromisoformat(p['start_date']).date()
            p_end = datetime.fromisoformat(p['end_date']).date()
            check((p_end - p_start).days + 1 == window, 'period length')
        check(data['current_period']['end_date'] == args['end_date'], 'end date')
        present = False
        for metric in data['requested_metrics']:
            report = data['metrics'].get(metric)
            check(report is not None, 'missing metric report')
            if report['status'] == 'ok':
                check(report['error'] is None, 'unexpected metric error')
                check(report['series'] is not None, 'missing metric series')
                for series in report['series'].values():
                    check(len(series['days']) == window, 'series day count')
                    present |= (series['current']['observed_days'] > 0
                                or series['previous']['observed_days'] > 0)
            else:
                check(report['series'] is None, 'failed metric series')
                check(bool(report['error']), 'missing metric error')
                if report['status'] == 'error':
                    raise SmokeFailure(next((e for e in ERRORS if e in report['error']),
                                            'metric error'))
        return present
    present = bool(data['records'])
    # Sample at most two pages, even for dense heart-rate streams.
    if data['has_more']:
        token = data['next_page_token']
        check(token, 'missing cursor')
        second = client.call(name, dict(args, page_token=token))
        check(second.get('next_page_token') != token, 'repeated cursor')
        present |= bool(second['records'])
    return present


def run(binary, live, tmp):
    env = dict(os.environ, HEALTH_MCP_PORT='0')
    if not live:
        env['GOOGLE_HEALTH_CONFIG_DIR'] = tmp
    cached = json.loads(subprocess.check_output([binary, 'google', 'status'], env=env,
                                                stderr=subprocess.DEVNULL, timeout=10))
    with subprocess.Popen([binary, 'serve'], env=env, stdout=subprocess.DEVNULL,
                          stderr=subprocess.PIPE) as server:
        try:
            check(select.select([server.stderr], [], [], 10)[0], 'startup timeout')
            match = re.search(rb'127\.0\.0\.1:(\d+)/mcp', server.stderr.readline())
            check(match and int(match[1]), 'listener')
            # Drain tracing without saving logs or blocking the server on a full pipe.
            threading.Thread(target=server.stderr.read, daemon=True).start()
            client = MCP(int(match[1]))
            check(client.call('status', {}) == cached, 'CLI status mismatch')
            print('PASS handshake, eleven tool schemas, status (CLI/structured/text)')
            if not live:
                check(cached['connection_state'] == 'not_configured', 'unexpected account')
                return True
            check(cached['connection_state'] == 'connected', 'not connected')
            ok = True
            for name, label, args in cases(datetime.now(timezone.utc).replace(microsecond=0)):
                try:
                    outcome = 'PASS' if probe(client, name, args) else 'EMPTY'
                except Exception as exc:
                    outcome = 'FAIL ' + category(exc)
                    ok = False
                print(name, label, outcome, flush=True)
            return ok
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                raise
            check(server.returncode == 0, 'shutdown')


def category(exc):
    return str(exc) if isinstance(exc, SmokeFailure) else type(exc).__name__


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('--live', action='store_true', help='read Google Health locally')
    options = parser.parse_args()
    if options.live and ('CI' in os.environ or 'GITHUB_ACTIONS' in os.environ):
        parser.error('live mode is local only')
    try:
        with tempfile.TemporaryDirectory() as directory:
            success = run(options.binary, options.live, directory)
    except Exception as error:
        print('FAIL', category(error))
        success = False
    raise SystemExit(0 if success else 1)
