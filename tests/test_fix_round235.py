"""Regression tests for audit round 235 (AUDIT #688-#726).

Covers 39 verified defects across ``wiwi/ir/`` and ``wiwi/server/`` (plus the
adjacent ``wiwi/wire/openai_responses.py`` query extraction and
``wiwi/providers/hermes_oauth.py`` single-poll loop fixed with them).
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import json
import time
from types import SimpleNamespace
from unittest.mock import patch

import httpx
import pytest
import respx
import sqlalchemy as sa
from asgi_lifespan import LifespanManager

from wiwi.config import (
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    RouterSettings,
    WiwiConfig,
    load_config_from_string,
)
from wiwi.core.context import RequestContext
from wiwi.ir import builtin_tools as bt
from wiwi.ir import types as ir
from wiwi.logging_core.events import LogEvent
from wiwi.logging_core.subsystem import SSEBroadcastSink
from wiwi.providers import hermes_oauth
from wiwi.providers.anthropic_adapter import AnthropicAdapter
from wiwi.server import backup as bk
from wiwi.server.app import _validate_alias_batch, create_app
from wiwi.server.routers import admin_logs as admin_logs_router
from wiwi.streaming import deltas as dl
from wiwi.wire import anthropic_messages as am
from wiwi.wire import openai_responses as oresp

# Batch A


'Self-contained regression tests for audit items 4, 5, and 29.'


def _a_ctx() -> RequestContext:
    return RequestContext(surface='responses', ir_req=ir.Request(model='gpt-5', messages=[]), group='gpt-5')


def _a_sse_events(blob: bytes) -> list[dict]:
    events = []
    for line in blob.decode().splitlines():
        if line.startswith('data: ') and line[6:] != '[DONE]':
            events.append(json.loads(line[6:]))
    return events


@pytest.mark.parametrize('wire_type,canonical', [('tool_search_tool_regex', 'tool_search_regex'), ('tool_search_tool_bm25', 'tool_search_bm25'), ('web_search', 'web_search'), ('tool_search_tool_regex_20251119', 'tool_search_regex'), ('tool_search_tool_bm25_20251119', 'tool_search_bm25'), ('web_search_20250305', 'web_search'), ('web_search_20991231', 'web_search'), ('tool_search_tool_regex_20991231', 'tool_search_regex')])
def test_unversioned_and_versioned_anthropic_builtin_types_map(wire_type, canonical):
    assert bt.canonical_for('anthropic', wire_type) == canonical


def test_anthropic_builtin_stem_matching_keeps_boundary_and_reverse_rules():
    assert bt.canonical_for('anthropic', 'web_search_extra') == 'web_search'
    assert bt.canonical_for('anthropic', 'web_searchx') is None
    assert bt.canonical_for('anthropic', 'tool_search_tool_regexx') is None
    assert bt.canonical_for('anthropic', 'tool_search_tool') is None
    assert bt.canonical_for('anthropic', 'code_execution_20250522') is None
    assert bt.canonical_for('openai_responses', 'tool_search') == 'tool_search_bm25'


def test_unversioned_tool_search_definition_decodes_as_canonical_builtin():
    req = am.decode_request({'model': 'claude-sonnet-4-5', 'max_tokens': 100, 'messages': [{'role': 'user', 'content': 'hi'}], 'tools': [{'type': 'tool_search_tool_regex', 'name': 'tool_search_tool_regex'}]})
    assert req.tools[0].builtin == 'tool_search_regex'


def test_responses_builtin_is_tool_search_recognizes_unversioned_names():
    assert oresp._builtin_is_tool_search('tool_search_tool_regex') is True
    assert oresp._builtin_is_tool_search('tool_search_tool_bm25') is True
    assert oresp._builtin_is_tool_search('tool_search_regex') is True
    assert oresp._builtin_is_tool_search('web_search') is False
    assert oresp._builtin_is_tool_search(None) is False


@pytest.mark.parametrize('builtin,args,expected_type,expected_query', [('tool_search_tool_regex', {'pattern': 'get_.*weather'}, 'tool_search_call', 'get_.*weather'), ('tool_search_tool_regex_20251119', {'pattern': 'orders'}, 'tool_search_call', 'orders'), ('tool_search_tool_bm25', {'query': 'crm tools'}, 'tool_search_call', 'crm tools'), ('tool_search_tool_bm25', {'query': 'crm', 'pattern': 'ignored'}, 'tool_search_call', 'crm'), ('web_search_20250305', {'query': 'weather', 'pattern': 'ignored'}, 'web_search_call', 'weather'), ('web_search', {'pattern': 'not-a-web-query'}, 'web_search_call', '')])
def test_responses_sync_hosted_query_extraction(builtin, args, expected_type, expected_query):
    turn = ir.AssistantTurn(text='', tool_calls=[ir.ToolUsePart(id='srv_1', name=builtin, args=args, builtin=builtin, block_type='server_tool_use')], thinking=[], usage=ir.Usage())
    body = oresp.encode_response(_a_ctx(), turn, 'gpt-5', 'req1')
    items = [i for i in body['output'] if i['type'] in ('tool_search_call', 'web_search_call')]
    assert len(items) == 1
    item = items[0]
    assert item['type'] == expected_type
    if expected_type == 'tool_search_call':
        assert item['execution'] == 'server'
        assert item['status'] == 'completed'
        assert item['arguments'] == {'query': expected_query}
        assert 'action' not in item
    else:
        assert item['action'] == {'type': 'search', 'query': expected_query}


@pytest.mark.parametrize('name,fragments,expected_query', [('tool_search_tool_regex', ['{"pattern":"get_.*weather"}'], 'get_.*weather'), ('tool_search_tool_regex', ['{"pattern":', '"get_.*weather"}'], 'get_.*weather'), ('tool_search_tool_bm25', ['{"query":"crm tools"}'], 'crm tools')])
def test_responses_stream_regex_tool_search_from_anthropic_events(name, fragments, expected_query):
    adapter = AnthropicAdapter()
    enc = oresp.ResponsesStreamEncoder('claude-m', 'req1')
    out = bytearray(enc.feed(dl.StreamStart(model='claude-m')) or b'')
    frames = [('message_start', {'type': 'message_start', 'message': {'id': 'msg_1', 'model': 'claude', 'usage': {'input_tokens': 10, 'output_tokens': 1}}}), ('content_block_start', {'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'server_tool_use', 'id': 'srvtoolu_1', 'name': name}})]
    for payload in fragments:
        frames.append(('content_block_delta', {'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'input_json_delta', 'partial_json': payload}}))
    frames.extend([('content_block_stop', {'type': 'content_block_stop', 'index': 0}), ('message_delta', {'type': 'message_delta', 'delta': {'stop_reason': 'pause_turn'}, 'usage': {'output_tokens': 5}}), ('message_stop', {'type': 'message_stop'})])
    for ev, data in frames:
        for d in adapter.decode_stream_event(ev, json.dumps(data).encode()):
            out.extend(enc.feed(d) or b'')
    out.extend(enc._completed() or b'')
    events = _a_sse_events(bytes(out))
    done = [e['item'] for e in events if e['type'] == 'response.output_item.done']
    assert len(done) == 1
    assert done[0]['type'] == 'tool_search_call'
    assert done[0]['arguments'] == {'query': expected_query}
    terminal = [e['response'] for e in events if e['type'] in ('response.completed', 'response.incomplete')][-1]
    assert terminal['output'] == done


a_MASTER = 'sk-wiwi-master-reg-a'


@respx.mock
async def test_live_responses_route_renders_unversioned_regex_tool_search(respx_mock):
    from wiwi.config import load_config_from_string
    from wiwi.server.app import create_app
    cfg = load_config_from_string(f'\ngeneral_settings:\n  master_key: {a_MASTER}\n  database_url: "sqlite+aiosqlite:///:memory:"\nproviders:\n  - name: ant\n    provider: anthropic\n    base_url: https://ant.test/v1\n    keys: [{{label: k1, key: sk-ant}}]\nmodel_list:\n  - model_name: claude-m\n    wiwi_params: {{provider: ant, model: claude-opus-4-5}}\n')
    ant_body = {'id': 'msg_1', 'type': 'message', 'role': 'assistant', 'model': 'claude-opus-4-5', 'content': [{'type': 'server_tool_use', 'id': 'srvtoolu_1', 'name': 'tool_search_tool_regex', 'input': {'pattern': 'weather'}}, {'type': 'tool_search_tool_result', 'tool_use_id': 'srvtoolu_1', 'content': {'type': 'tool_search_tool_search_result', 'tool_references': [{'type': 'tool_reference', 'tool_name': 'get_weather'}]}}], 'stop_reason': 'tool_use', 'stop_sequence': None, 'usage': {'input_tokens': 10, 'output_tokens': 5}}
    route = respx_mock.post('https://ant.test/v1/messages').mock(return_value=httpx.Response(200, json=ant_body))
    app = create_app(cfg)
    async with LifespanManager(app), httpx.AsyncClient(transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url='http://t') as client:
        resp = await client.post('/v1/responses', json={'model': 'claude-m', 'input': 'find weather tools', 'tools': [{'type': 'tool_search'}]}, headers={'Authorization': f'Bearer {a_MASTER}'})
    assert resp.status_code == 200, resp.text
    assert route.call_count == 1
    items = [i for i in resp.json()['output'] if i['type'].endswith('_call')]
    assert len(items) == 1
    assert items[0]['type'] == 'tool_search_call'
    assert items[0]['arguments'] == {'query': 'weather'}


@pytest.mark.parametrize('budget,expected', [(0, 'none'), (-1, 'none'), (-10 ** 400, 'none'), (True, 'none'), (False, 'none'), (1, 'low'), (2048, 'low'), (2049, 'medium'), (16000, 'medium'), (16001, 'high'), (48000, 'high'), (48001, 'xhigh'), (64000, 'xhigh'), (8000.0, 'medium'), (float('nan'), 'none'), (float('inf'), 'none'), (float('-inf'), 'none'), (10 ** 30, 'xhigh'), (10 ** 400, 'xhigh')])
def test_thinking_budget_to_effort_handles_huge_ints_without_overflow(budget, expected):
    assert ir.thinking_budget_to_effort(budget) == expected
    assert ir.GenParams(thinking_budget=budget).effective_reasoning_effort() == expected


@respx.mock
async def test_live_messages_huge_digit_string_thinking_budget_does_not_500(respx_mock):
    from wiwi.config import load_config_from_string
    from wiwi.server.app import create_app
    cfg = load_config_from_string(f'\ngeneral_settings:\n  master_key: {a_MASTER}\n  database_url: "sqlite+aiosqlite:///:memory:"\nproviders:\n  - name: oai\n    provider: openai\n    base_url: https://oai.test/v1\n    keys: [{{label: k1, key: sk-a}}]\nmodel_list:\n  - model_name: gpt-m\n    wiwi_params: {{provider: oai, model: gpt-5.4}}\n')
    route = respx_mock.post('https://oai.test/v1/chat/completions').mock(return_value=httpx.Response(200, json={'id': 'c1', 'object': 'chat.completion', 'created': 1, 'model': 'gpt-5.4', 'choices': [{'index': 0, 'message': {'role': 'assistant', 'content': 'ok'}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': 1, 'completion_tokens': 1, 'total_tokens': 2}}))
    app = create_app(cfg)
    async with LifespanManager(app), httpx.AsyncClient(transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url='http://t') as client:
        resp = await client.post('/v1/messages', json={'model': 'gpt-m', 'max_tokens': 1024, 'messages': [{'role': 'user', 'content': 'hi'}], 'thinking': {'type': 'enabled', 'budget_tokens': '1' + '0' * 400}}, headers={'x-api-key': a_MASTER, 'anthropic-version': '2023-06-01'})
    assert resp.status_code == 200, resp.text
    assert route.call_count == 1


@pytest.mark.parametrize('value,expected', [(1, 1.0), (-0.5, -0.5), (10 ** 30, float(10 ** 30)), (True, None), (False, None), ('1', None), (float('nan'), None), (float('inf'), None), (float('-inf'), None), (10 ** 400, None), (-10 ** 400, None)])
def test_coerce_float_is_total_on_huge_ints(value, expected):
    from wiwi.ir import translation as tr
    assert tr.coerce_float(value) == expected


def test_wire_number_and_number_map_and_drop_malformed_are_total_on_huge_int():
    from wiwi.ir import translation as tr
    assert tr.wire_number(10 ** 400) is True
    assert tr.wire_number(-10 ** 400) is True
    assert tr.wire_number(True) is False
    assert tr.wire_number(float('inf')) is False
    assert tr.wire_number(float('nan')) is False
    assert tr.wire_number_map({'k': 10 ** 400}) is True
    assert tr.wire_number_map({'k': float('inf')}) is False
    typed = {'k': tr.wire_number, 'm': tr.wire_number_map}
    kept = tr.drop_malformed({'k': 10 ** 400, 'm': {'j': 10 ** 400}}, typed)
    assert kept == {'k': 10 ** 400, 'm': {'j': 10 ** 400}}
    assert tr.drop_malformed({'k': 10 ** 400}, {'k': lambda v: tr.coerce_float(v) is not None}) == {}



# Batch B


'Regression tests for the app.py audit batch (items 2, 6, 7, 8, 9, 26, 27, 28).'


b_MASTER = 'sk-wiwi-master-test'


b_AUTH = {'Authorization': f'Bearer {b_MASTER}'}


b_UP_BODY = {'id': 'chatcmpl-c', 'object': 'chat.completion', 'model': 'gpt-4o', 'choices': [{'index': 0, 'message': {'role': 'assistant', 'content': 'hello'}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': 5, 'completion_tokens': 2}}


def b_make_cfg(tmpdir, store: bool=False, extra_router: str='', extra_wiwi: str='', extra_general: str=''):
    return load_config_from_string(f'\ngeneral_settings:\n  master_key: {b_MASTER}\n  database_url: "sqlite+aiosqlite:///{tmpdir}/wiwi.db"\n  {extra_general}\nproviders:\n  - name: p1\n    provider: openai\n    base_url: https://api.openai.com/v1\n    keys: [{{label: default, key: sk-upstream}}]\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {{provider: p1, model: gpt-4o}}\nrouter_settings:\n  stream_journal_dir: "{tmpdir}/journals"\n  {extra_router}\nwiwi_settings:\n  store_responses: {str(store).lower()}\n  {extra_wiwi}\n')


@contextlib.asynccontextmanager
async def b_running_app(cfg):
    app = create_app(cfg)
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app, raise_app_exceptions=False)
        async with httpx.AsyncClient(transport=transport, base_url='http://test') as client:
            yield (app, client)


def test_alias_chain_longer_than_8_hops_accepted_unit():
    groups = {'final-group': [object()]}
    set_map = {f'a{i}': f'a{i + 1}' for i in range(12)}
    set_map['a12'] = 'final-group'
    live, err = _validate_alias_batch({}, set_map, [], groups, {})
    assert err is None, err
    assert live['a12'] == 'final-group'
    _live, cycle_err = _validate_alias_batch({}, {'c0': 'c1', 'c1': 'c0'}, [], groups, {})
    assert cycle_err is not None and 'cycle' in cycle_err
    _live, shadow_err = _validate_alias_batch({}, {'final-group': 'a1'}, [], groups, {})
    assert shadow_err is not None and 'shadows' in shadow_err


async def test_alias_chain_longer_than_8_hops_via_admin_and_router(tmp_path):
    set_map = {f'a{i}': f'a{i + 1}' for i in range(11)}
    set_map['a11'] = 'gpt-4o'
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        r = await c.post('/admin/aliases', headers=b_AUTH, json={'set': set_map})
        assert r.status_code == 200, r.text
        group, deps = app.state.wiwi.router.resolve_group('a0')
        assert group == 'gpt-4o'
        assert deps


async def _b_post_chunked(client: httpx.AsyncClient, path: str, payload: bytes):

    async def gen():
        yield payload
    return await client.post(path, content=gen(), headers={'content-type': 'application/json'})


async def test_early_413_messages_matches_chunked_413_envelope(tmp_path):
    cfg = b_make_cfg(tmp_path, extra_wiwi='max_request_body_mb: 1')
    big = b'{"model":"gpt-4o","input":"' + b'x' * (1024 * 1024 + 64) + b'"}'
    async with b_running_app(cfg) as (_app, c):
        r_cl = await c.post('/v1/messages', content=big, headers={'content-type': 'application/json'})
        r_ch = await _b_post_chunked(c, '/v1/messages', big)
        assert r_cl.status_code == 413, r_cl.text
        assert r_ch.status_code == 413, r_ch.text
        b_cl, b_ch = (r_cl.json(), r_ch.json())
        assert b_cl.get('type') == 'error', b_cl
        assert isinstance(b_cl.get('request_id'), str) and b_cl['request_id'], b_cl
        assert b_cl['request_id'] == r_cl.headers.get('x-wiwi-request-id')
        b_ch_no_rid = {k: v for k, v in b_ch.items() if k != 'request_id'}
        b_cl_no_rid = {k: v for k, v in b_cl.items() if k != 'request_id'}
        assert b_cl_no_rid == b_ch_no_rid, (b_cl, b_ch)
        assert b_cl['error']['type'] == 'invalid_request_error'
        assert b_cl['error']['type'] == b_ch['error']['type']


async def test_early_413_responses_matches_chunked_413_envelope(tmp_path):
    cfg = b_make_cfg(tmp_path, extra_wiwi='max_request_body_mb: 1')
    big = b'{"model":"gpt-4o","input":"' + b'x' * (1024 * 1024 + 64) + b'"}'
    async with b_running_app(cfg) as (_app, c):
        r_cl = await c.post('/v1/responses', content=big, headers={'content-type': 'application/json'})
        r_ch = await _b_post_chunked(c, '/v1/responses', big)
        assert r_cl.status_code == 413 and r_ch.status_code == 413
        b_cl, b_ch = (r_cl.json(), r_ch.json())
        assert b_cl.get('error', {}).get('param', 'missing') is None, b_cl
        strip = lambda b: {k: v for k, v in b.items() if k != 'request_id'}
        assert strip(b_cl) == strip(b_ch), (b_cl, b_ch)


async def test_unpriced_model_header_sanitizes_control_chars(tmp_path):
    import h11
    import orjson
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        st = app.state.wiwi
        r = await c.post('/admin/model-groups/x/deployments', headers=b_AUTH, json={'group': 'grp\r\nX-Inject\x00', 'provider': 'p1', 'model_id': 'no-price-model'})
        assert r.status_code in (200, 201), r.text
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 100.0})
        assert r.status_code in (200, 201), r.text
        sk = r.json()['key']

        def _up(_req):
            return httpx.Response(200, json=b_UP_BODY)
        st.gateways['chat']._client = httpx.AsyncClient(transport=httpx.MockTransport(_up))
        body = orjson.dumps({'model': 'grp\r\nX-Inject\x00', 'messages': [{'role': 'user', 'content': 'hi'}]})
        scope = {'type': 'http', 'asgi': {'version': '3.0', 'spec_version': '2.4'}, 'http_version': '1.1', 'method': 'POST', 'scheme': 'http', 'path': '/v1/chat/completions', 'raw_path': b'/v1/chat/completions', 'query_string': b'', 'root_path': '', 'headers': [(b'authorization', f'Bearer {sk}'.encode()), (b'content-type', b'application/json'), (b'content-length', str(len(body)).encode())], 'client': ('127.0.0.1', 1234), 'server': ('test', 80), 'state': {}}
        sent = []
        done = False

        async def receive():
            nonlocal done
            if not done:
                done = True
                return {'type': 'http.request', 'body': body, 'more_body': False}
            return {'type': 'http.disconnect'}

        async def send(msg):
            sent.append(msg)
        await app(scope, receive, send)
        start = next(m for m in sent if m['type'] == 'http.response.start')
        assert start['status'] == 200
        vals = [v for k, v in start['headers'] if k == b'x-wiwi-unpriced-model']
        assert vals, 'x-wiwi-unpriced-model header missing'
        for v in vals:
            assert all(32 <= b < 127 or b >= 128 for b in v), v
        h11.Response(status_code=start['status'], headers=start['headers'])


@respx.mock
async def test_responses_store_put_failure_still_returns_200(tmp_path):
    import sqlalchemy as sa
    respx.post('https://api.openai.com/v1/chat/completions').respond(200, json=b_UP_BODY)
    async with b_running_app(b_make_cfg(tmp_path, store=True)) as (app, c):
        st = app.state.wiwi
        r = await c.put('/admin/pricing/gpt-4o', headers=b_AUTH, json={'input_per_1m': 1.0, 'output_per_1m': 2.0})
        assert r.status_code == 200, r.text
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 100.0})
        sk = r.json()['key']
        async with st.response_store.engine.begin() as conn:
            await conn.execute(sa.text('DROP TABLE stored_responses'))
        r = await c.post('/v1/responses', headers={'Authorization': f'Bearer {sk}'}, json={'model': 'gpt-4o', 'input': 'hello there'})
        assert r.status_code == 200, r.text
        info = await st.auth.authenticate(sk)
        assert info.spend_to_date > 0, info.spend_to_date
        assert info.budget_reserved == 0.0, info.budget_reserved


@respx.mock
async def test_reserve_budget_outage_admits_post_hoc_without_reservation(tmp_path):
    import sqlite3
    route = respx.post('https://api.openai.com/v1/chat/completions').respond(200, json=b_UP_BODY)
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        st = app.state.wiwi
        r = await c.put('/admin/pricing/gpt-4o', headers=b_AUTH, json={'input_per_1m': 10.0, 'output_per_1m': 20.0})
        assert r.status_code == 200, r.text
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 100.0})
        sk = r.json()['key']
        releases = []
        real_release = st.auth.release_budget_reservation

        async def spy_release(key_id, amount):
            releases.append(amount)
            return await real_release(key_id, amount)

        async def boom_reserve(_key_id, _amount):
            raise sqlite3.OperationalError('database is locked')
        st.auth.reserve_budget = boom_reserve
        st.auth.release_budget_reservation = spy_release
        try:
            r = await c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json={'model': 'gpt-4o', 'messages': [{'role': 'user', 'content': 'hi'}]})
        finally:
            st.auth.release_budget_reservation = real_release
        assert r.status_code == 200, r.text
        assert route.call_count == 1
        info = await st.auth.authenticate(sk)
        assert info.spend_to_date > 0, info.spend_to_date
        assert info.budget_reserved == 0.0, info.budget_reserved
        assert all(a == 0 for a in releases), releases


@respx.mock
async def test_reserve_budget_false_still_returns_402(tmp_path):
    respx.post('https://api.openai.com/v1/chat/completions').respond(200, json=b_UP_BODY)
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        st = app.state.wiwi
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 100.0})
        sk = r.json()['key']

        async def refuse(_key_id, _amount):
            return False
        st.auth.reserve_budget = refuse
        r = await c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json={'model': 'gpt-4o', 'messages': [{'role': 'user', 'content': 'hi'}]})
        assert r.status_code == 402, r.text
        assert r.json()['error']['code'] == 'budget_exceeded'


async def test_spa_fallback_skips_api_namespaces(tmp_path, monkeypatch):
    static_dir = tmp_path / 'spa_static'
    static_dir.mkdir()
    (static_dir / 'index.html').write_text('<html><body>SPA-ENTRY-MARKER</body></html>')
    monkeypatch.setenv('WIWI_STATIC_DIR', str(static_dir))
    async with b_running_app(b_make_cfg(tmp_path)) as (_app, c):
        for path in ('/login', '/playground', '/docs', '/admin/ui/'):
            r = await c.get(path)
            assert r.status_code == 200, (path, r.status_code)
            assert 'SPA-ENTRY-MARKER' in r.text
            assert 'text/html' in r.headers.get('content-type', '')
        r = await c.get('/assets/does-not-exist.js')
        assert r.status_code == 404 and 'text/html' not in r.headers['content-type']
        for path in ('/v1/does-not-exist', '/v1', '/v1/responses', '/admin/does-not-exist', '/admin', '/auth/does-not-exist', '/public/does-not-exist', '/health/does-not-exist'):
            r = await c.get(path)
            assert r.status_code in (401, 404, 405), (path, r.status_code, r.text[:100])
            assert 'text/html' not in r.headers.get('content-type', ''), (path, r.status_code, r.headers.get('content-type'))
        r = await c.get('/v1/chat/completions')
        assert r.status_code in (404, 405), (r.status_code, r.text[:100])
        assert 'text/html' not in r.headers.get('content-type', '')
        r = await c.get('/v1/does-not-exist')
        assert r.status_code == 404
        assert 'error' in r.json() or 'detail' in r.json()


@respx.mock
async def test_partial_usage_on_wiwi_error_is_charged_not_refunded(tmp_path):
    from wiwi.ir import types as ir
    from wiwi.providers.base import WiwiError
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        st = app.state.wiwi
        gw = st.gateways['chat']
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 10.0})
        sk = r.json()['key']
        kid = r.json()['id']

        async def fail_with_partial(ctx):
            ctx.usage = ir.Usage(prompt_tokens=1000, completion_tokens=500)
            ctx.cost = 0.002
            raise WiwiError(502, 'api_error', 'upstream cut mid-generation', retryable=False)
        gw.complete = fail_with_partial
        r = await c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json={'model': 'gpt-4o', 'messages': [{'role': 'user', 'content': 'hi'}]})
        assert r.status_code == 502, r.text
        info = await st.auth.authenticate(sk)
        assert abs(info.spend_to_date - 0.002) < 1e-09, info.spend_to_date
        assert info.budget_reserved == 0.0, info.budget_reserved
        evs = [e for _, e in await st.logs.sse.replay('request', 0) if getattr(e, 'key_id', None) == kid]
        assert evs and evs[-1].cost > 0, evs


async def test_partial_usage_on_non_wiwi_error_is_charged(tmp_path):
    from wiwi.ir import types as ir
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        st = app.state.wiwi
        gw = st.gateways['chat']
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 10.0})
        sk = r.json()['key']

        async def fail_with_partial(ctx):
            ctx.usage = ir.Usage(prompt_tokens=200, completion_tokens=50)
            ctx.cost = 0.0015
            raise RuntimeError('encoder exploded after partial billing')
        gw.complete = fail_with_partial
        r = await c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json={'model': 'gpt-4o', 'messages': [{'role': 'user', 'content': 'hi'}]})
        assert r.status_code == 500, r.text
        info = await st.auth.authenticate(sk)
        assert abs(info.spend_to_date - 0.0015) < 1e-09, info.spend_to_date
        assert info.budget_reserved == 0.0, info.budget_reserved


async def _b_db_budget_row(st, kid: str):
    import sqlalchemy as sa
    async with st.auth.engine.connect() as conn:
        row = (await conn.execute(sa.text('SELECT budget_reserved, spend_to_date FROM vkeys WHERE id=:i'), {'i': kid})).one()
    return tuple(row) if row is not None else None


async def test_cancel_nonstream_inflight_releases_reservation_and_no_false_402(tmp_path):
    cfg = b_make_cfg(tmp_path)
    async with b_running_app(cfg) as (app, c):
        st = app.state.wiwi
        gw = st.gateways['chat']
        st.cost.prices['openai/gpt-4o'] = {'input_cost_per_token': 0.002, 'output_cost_per_token': 0.002}
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 0.8})
        sk, kid = (r.json()['key'], r.json()['id'])
        orig_complete = gw.complete
        entered = asyncio.Event()

        async def slow_complete(_ctx):
            entered.set()
            await asyncio.sleep(30)
        gw.complete = slow_complete
        body = {'model': 'gpt-4o', 'messages': [{'role': 'user', 'content': 'hi'}]}
        t = asyncio.create_task(c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json=body))
        try:
            await asyncio.wait_for(entered.wait(), timeout=5)
            for _ in range(100):
                row = await _b_db_budget_row(st, kid)
                if row and row[0] > 0:
                    break
                await asyncio.sleep(0.01)
            assert row[0] > 0, f'reservation never landed in DB: {row}'
            t.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await t
            after = await _b_db_budget_row(st, kid)
            assert after is not None and after[0] == 0.0, f'budget reservation leaked after cancel: {after}'
            assert after[1] == 0.0, f'cancelled unused request charged: {after}'
        finally:
            gw.complete = orig_complete
        with respx.mock:
            respx.post('https://api.openai.com/v1/chat/completions').respond(200, json=b_UP_BODY)
            r2 = await c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json=body)
        assert r2.status_code == 200, r2.text


async def test_cancel_stream_connect_releases_reservation_and_no_false_402(tmp_path):
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        st = app.state.wiwi
        gw = st.gateways['chat']
        st.cost.prices['openai/gpt-4o'] = {'input_cost_per_token': 0.002, 'output_cost_per_token': 0.002}
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 0.8})
        sk, kid = (r.json()['key'], r.json()['id'])
        orig_stream = gw.stream
        entered = asyncio.Event()

        async def slow_stream(_ctx):
            entered.set()
            await asyncio.sleep(30)
            yield None
        gw.stream = slow_stream
        body = {'model': 'gpt-4o', 'stream': True, 'messages': [{'role': 'user', 'content': 'hi'}]}
        t = asyncio.create_task(c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json=body))
        try:
            await asyncio.wait_for(entered.wait(), timeout=5)
            row = None
            for _ in range(100):
                row = await _b_db_budget_row(st, kid)
                if row and row[0] > 0:
                    break
                await asyncio.sleep(0.01)
            assert row is not None and row[0] > 0, row
            t.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await t
            after = await _b_db_budget_row(st, kid)
            assert after is not None and after[0] == 0.0, f'budget reservation leaked after stream connect cancel: {after}'
        finally:
            gw.stream = orig_stream
        sse = 'data: {"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":null}]}\n\ndata: {"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}\n\ndata: [DONE]\n\n'
        with respx.mock:
            respx.post('https://api.openai.com/v1/chat/completions').respond(200, content=sse.encode(), headers={'content-type': 'text/event-stream'})
            r2 = await c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json=body)
        assert r2.status_code == 200, r2.text
        info = await st.auth.authenticate(sk)
        assert info.budget_reserved == 0.0


async def test_cancel_nonstream_with_priced_partial_usage_charges_partial(tmp_path):
    from wiwi.ir import types as ir
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        st = app.state.wiwi
        gw = st.gateways['chat']
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 10.0})
        sk = r.json()['key']
        orig_complete = gw.complete
        entered = asyncio.Event()

        async def cancel_with_partial(ctx):
            entered.set()
            try:
                await asyncio.sleep(30)
            except asyncio.CancelledError:
                ctx.usage = ir.Usage(prompt_tokens=500, completion_tokens=200)
                ctx.cost = 0.003
                raise
        gw.complete = cancel_with_partial
        t = asyncio.create_task(c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json={'model': 'gpt-4o', 'messages': [{'role': 'user', 'content': 'hi'}]}))
        try:
            await asyncio.wait_for(entered.wait(), timeout=5)
            t.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await t
            info = await st.auth.authenticate(sk)
            assert abs(info.spend_to_date - 0.003) < 1e-09, info.spend_to_date
            assert info.budget_reserved == 0.0, info.budget_reserved
        finally:
            gw.complete = orig_complete


async def test_real_force_stream_eof_partial_usage_settles_spend(tmp_path):
    """Real Gateway._complete_via_stream path: 1 chunk then EOF -> 502 + spend."""
    import wiwi.core.gateway as gw_mod

    class SSEByteStream(httpx.AsyncByteStream):

        async def __aiter__(self):
            yield b'data: {"id":"c1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"partial answer from upstream"},"finish_reason":null}]}\n\n'

        async def aclose(self):
            pass
    cfg = b_make_cfg(tmp_path, extra_router='num_retries: 0')
    async with b_running_app(cfg) as (app, c):
        st = app.state.wiwi
        orig_fresh = gw_mod.fresh_adapter

        def patched_fresh(ptype):
            a = orig_fresh(ptype)
            if ptype == 'openai':
                a.force_stream = True
            return a
        calls = {'n': 0}

        def upstream(_req):
            calls['n'] += 1
            return httpx.Response(200, stream=SSEByteStream(), headers={'content-type': 'text/event-stream'})
        gw_mod.fresh_adapter = patched_fresh
        try:
            st.gateways['chat']._client = httpx.AsyncClient(transport=httpx.MockTransport(upstream))
            r = await c.put('/admin/pricing/gpt-4o', headers=b_AUTH, json={'input_per_1m': 10.0, 'output_per_1m': 20.0})
            assert r.status_code == 200, r.text
            r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 10.0})
            sk = r.json()['key']
            r = await c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json={'model': 'gpt-4o', 'messages': [{'role': 'user', 'content': 'hi'}]})
            assert r.status_code == 502, (r.status_code, r.text)
            info = await st.auth.authenticate(sk)
            assert calls['n'] >= 1
            assert info.spend_to_date > 0, info.spend_to_date
            assert info.budget_reserved == 0.0, info.budget_reserved
            evs = [e for _, e in await st.logs.sse.replay('request', 0)]
            assert evs and evs[-1].cost > 0, [(e.status, e.cost) for e in evs]
        finally:
            gw_mod.fresh_adapter = orig_fresh


async def test_cancel_stream_before_connect_after_journal_open_releases(tmp_path):
    """Cancellation inside dispatch try before stream exists releases slots."""
    async with b_running_app(b_make_cfg(tmp_path)) as (app, c):
        st = app.state.wiwi
        r = await c.post('/admin/keys/generate', headers=b_AUTH, json={'name': 'k', 'max_budget': 10.0})
        sk, kid = (r.json()['key'], r.json()['id'])
        orig_open = st.journals.open
        entered = asyncio.Event()
        state = {'n': 0}

        async def slow_open(*a, **kw):
            state['n'] += 1
            if state['n'] == 1:
                entered.set()
                await asyncio.sleep(30)
            return await orig_open(*a, **kw)
        st.journals.open = slow_open
        try:
            t = asyncio.create_task(c.post('/v1/chat/completions', headers={'Authorization': f'Bearer {sk}'}, json={'model': 'gpt-4o', 'stream': True, 'messages': [{'role': 'user', 'content': 'hi'}]}))
            await asyncio.wait_for(entered.wait(), timeout=5)
            t.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await t
            row = await _b_db_budget_row(st, kid)
            assert row is not None and row[0] == 0.0, row
        finally:
            st.journals.open = orig_open



# Batch C


'Regression tests for the 13 verified config_store / backup bugs.'


c_MASTER = 'sk-master-test'


c_H = {'Authorization': f'Bearer {c_MASTER}'}


def c_make_cfg(db_path, extra_providers=(), model_list=None):
    provs = [ProviderDef(name='p1', provider='openai', keys=[KeyDef(label='default', key='sk-yaml-orig')])]
    provs.extend(extra_providers)
    if model_list is None:
        model_list = [ModelEntry(model_name='gpt-4o', wiwi_params=DeploymentParams(provider='p1', model='gpt-4o'))]
    return WiwiConfig(providers=provs, model_list=model_list, general_settings=GeneralSettings(master_key=c_MASTER, database_url=f'sqlite+aiosqlite:///{db_path}'))


@contextlib.asynccontextmanager
async def c_boot(cfg, raise_exc=False):
    app = create_app(cfg)
    async with LifespanManager(app), httpx.AsyncClient(transport=httpx.ASGITransport(app=app, raise_app_exceptions=raise_exc), base_url='http://t', headers=c_H) as client:
        yield (app, client)


async def test_item1_delete_yaml_key_after_override_stays_deleted(tmp_path):
    db = tmp_path / 't1.db'
    async with c_boot(c_make_cfg(db)) as (_app, c):
        r = await c.patch('/admin/providers/p1/keys/default', json={'secret': 'sk-rotated'})
        assert r.status_code == 200, r.text
        r = await c.delete('/admin/providers/p1/keys/default')
        assert r.status_code == 200, r.text
    async with c_boot(c_make_cfg(db)) as (app2, _c2):
        keys = app2.state.wiwi.router.providers['p1'].keys
        assert [(k.label, k.secret) for k in keys] == []
        async with app2.state.wiwi.config_store.engine.connect() as conn:
            row = (await conn.execute(sa.text("SELECT secret, enabled, detached FROM provider_keys WHERE provider_name='p1' AND label='default'"))).first()
        assert row is not None and row[2] == 1 and (row[1] == 0) and (row[0] == '')


async def test_item3_apply_prices_merges_base_and_skips_zero_base_row(tmp_path):
    db_a = tmp_path / 't3a.db'
    async with c_boot(c_make_cfg(db_a)) as (_app, c):
        r = await c.put('/admin/pricing/partial-m', json={'input_per_1m': 5.0, 'output_per_1m': 10.0})
        assert r.status_code == 200, r.text
        doc = {'kind': 'wiwi.backup', 'version': 1, 'prices': [{'model_id': 'partial-m', 'cache_read_input_cost_per_token': 1e-06}]}
        r = await c.post('/admin/backup/import?sections=prices', json=doc)
        assert r.status_code == 200, r.text
        st = _app.state.wiwi
        assert st.cost.prices['partial-m']['input_cost_per_token'] == 5e-06
        rows = [p for p in await st.config_store.load_prices() if p['model_id'] == 'partial-m']
        assert rows[0]['input_cost_per_token'] == 5e-06
        assert rows[0]['output_cost_per_token'] == 1e-05
    async with c_boot(c_make_cfg(db_a)) as (app2, _c):
        assert app2.state.wiwi.cost.cost('partial-m', 1000000, 1000000) == 15.0
    db_b = tmp_path / 't3b.db'
    scoped_doc = {'kind': 'wiwi.backup', 'version': 1, 'prices': [{'model_id': 'scoped-only', 'providers': {'p1': {'input_cost_per_token': 1e-06, 'output_cost_per_token': 2e-06}}}]}
    async with c_boot(c_make_cfg(db_b)) as (app, c):
        r = await c.post('/admin/backup/import?sections=prices', json=scoped_doc)
        assert r.status_code == 200, r.text
        assert not await app.state.wiwi.config_store.load_prices()
        entry = app.state.wiwi.cost.prices['scoped-only']
        assert 'input_cost_per_token' not in entry
        assert entry['providers']['p1']['input_cost_per_token'] == 1e-06
    async with c_boot(c_make_cfg(db_b)) as (app2, _c):
        cost = app2.state.wiwi.cost
        assert cost.resolve('scoped-only', 'openai', 'other-acct') is None
        resolved = cost.resolve('scoped-only', 'openai', 'p1')
        assert resolved is not None and resolved['input_cost_per_token'] == 1e-06
    db_c = tmp_path / 't3c.db'
    async with c_boot(c_make_cfg(db_c)) as (app, c):
        await c.put('/admin/pricing/keep-base', json={'input_per_1m': 3.0, 'output_per_1m': 6.0})
        doc = {'kind': 'wiwi.backup', 'version': 1, 'prices': [{'model_id': 'keep-base', 'providers': {'openai': {'input_cost_per_token': 1e-06}}}]}
        r = await c.post('/admin/backup/import?sections=prices', json=doc)
        assert r.status_code == 200, r.text
        assert app.state.wiwi.cost.prices['keep-base']['input_cost_per_token'] == 3e-06
    async with c_boot(c_make_cfg(db_c)) as (app2, _c):
        e = app2.state.wiwi.cost.prices['keep-base']
        assert e['input_cost_per_token'] == 3e-06
        assert e['providers']['openai']['input_cost_per_token'] == 1e-06


async def test_item11_export_prices_includes_scoped_only_and_round_trips(tmp_path):
    db = tmp_path / 't11_src.db'
    async with c_boot(c_make_cfg(db)) as (_app, c):
        r = await c.put('/admin/pricing/scoped-model?provider=p1', json={'input_per_1m': 1.0, 'output_per_1m': 2.0})
        assert r.status_code == 200, r.text
        r = await c.put('/admin/pricing/both-model', json={'input_per_1m': 3.0, 'output_per_1m': 4.0})
        assert r.status_code == 200, r.text
        doc = (await c.get('/admin/backup', params={'sections': 'prices'})).json()
    scoped_entries = [e for e in doc['prices'] if e['model_id'] == 'scoped-model']
    assert len(scoped_entries) == 1
    entry = scoped_entries[0]
    assert 'input_cost_per_token' not in entry
    assert entry['providers']['p1']['input_cost_per_token'] == 1e-06
    dst_db = tmp_path / 't11_dst.db'
    async with c_boot(c_make_cfg(dst_db)) as (dst_app, dst_c):
        r = await dst_c.post('/admin/backup/import?sections=prices', json=doc)
        assert r.status_code == 200, r.text
        st = dst_app.state.wiwi
        assert st.cost.resolve('scoped-model', 'openai', 'other') is None
        assert st.cost.resolve('scoped-model', 'openai', 'p1')['input_cost_per_token'] == 1e-06
        assert st.cost.resolve('scoped-model', 'openai', None) is None
        assert st.cost.resolve('both-model', None, None) is not None
    async with c_boot(c_make_cfg(dst_db)) as (dst_app2, _c2):
        cost = dst_app2.state.wiwi.cost
        assert cost.resolve('scoped-model', 'openai', 'other') is None
        assert cost.resolve('scoped-model', 'openai', 'p1')['input_cost_per_token'] == 1e-06
        assert cost.cost('both-model', 1000000, 1000000) == 7.0


async def test_item12_backup_rejects_negative_prices_and_limits(tmp_path):
    db = tmp_path / 't12.db'
    async with c_boot(c_make_cfg(db)) as (_app, c):
        bad_docs = [{'prices': [{'model_id': 'neg', 'input_cost_per_token': -0.001}]}, {'prices': [{'model_id': 'neg', 'output_cost_per_token': -1.0}]}, {'prices': [{'model_id': 'neg', 'input_cost_per_token': 1e-06, 'providers': {'p1': {'output_cost_per_token': -0.5}}}]}, {'prices': [{'model_id': 'neg', 'input_cost_per_token': 1e-06, 'providers': {'p1': {'cache_read_input_cost_per_token': -0.5}}}]}, {'prices': [{'model_id': 'm', 'input_cost_per_token': 1e-06, 'max_input_tokens': 0}]}, {'prices': [{'model_id': 'm', 'input_cost_per_token': 1e-06, 'max_output_tokens': -3}]}, {'prices': [{'model_id': 'm', 'input_cost_per_token': 1e-06, 'max_input_tokens': 2 ** 70}]}]
        base_dep = {'group_name': 'gpt-4o', 'provider_name': 'p1', 'model_id': 'gpt-4o'}
        for extra in ({'rpm': -5}, {'rpm': 0}, {'tpm': -10}, {'tpm': 0}, {'max_tokens': -100}, {'max_tokens': 2 ** 70}, {'timeout': -1.5}, {'timeout': 0}, {'weight': 2 ** 70}):
            bad_docs.append({'deployments': [{**base_dep, **extra}]})
        for section_payload in bad_docs:
            doc = {'kind': 'wiwi.backup', 'version': 1, **section_payload}
            r = await c.post('/admin/backup/import', json=doc)
            assert r.status_code == 400, (section_payload, r.status_code, r.text)
        ok_doc = {'kind': 'wiwi.backup', 'version': 1, 'deployments': [{**base_dep, 'rpm': 10, 'tpm': 5000, 'max_tokens': 1024, 'timeout': 3.5, 'weight': 2}], 'prices': [{'model_id': 'ok-price', 'input_cost_per_token': 0.0, 'output_cost_per_token': 1e-06, 'max_input_tokens': 4096, 'providers': {'p1': {'input_cost_per_token': 0.0}}}]}
        r = await c.post('/admin/backup/import', json=ok_doc)
        assert r.status_code == 200, r.text


async def test_item13_backup_aliases_enforces_admin_alias_rules(tmp_path):
    db = tmp_path / 't13.db'
    async with c_boot(c_make_cfg(db)) as (app, c):
        bad_alias_maps = [{'gpt-4o': 'gpt-4o-alt'}, {'x': 'y', 'y': 'x'}, {'self': 'self'}, {'f': {'target': 'gpt-4o', 'fork': True}}, {'': 'gpt-4o'}, {'e': ''}]
        r = await c.post('/admin/model-groups/cheap/deployments', json={'provider': 'p1', 'model_id': 'cheap-m'})
        assert r.status_code in (200, 201), r.text
        bad_alias_maps[0] = {'gpt-4o': 'cheap'}
        for amap in bad_alias_maps:
            r = await c.post('/admin/backup/import?sections=aliases', json={'kind': 'wiwi.backup', 'version': 1, 'aliases': amap})
            assert r.status_code == 400, (amap, r.status_code, r.text)
            assert not app.state.wiwi.router.settings.model_group_alias, amap
        app.state.wiwi.router.set_provider_alias('p1', 'prov-alias')
        r = await c.post('/admin/backup/import?sections=aliases', json={'kind': 'wiwi.backup', 'version': 1, 'aliases': {'prov-alias': 'gpt-4o'}})
        assert r.status_code == 400, r.text
        good = {'smart': 'gpt-4o', 'turbo': {'target': 'gpt-4o', 'force_mapping': False}, 'ghost-tombstone': None}
        r = await c.post('/admin/backup/import?sections=aliases', json={'kind': 'wiwi.backup', 'version': 1, 'aliases': good})
        assert r.status_code == 200, r.text
        assert app.state.wiwi.router.resolve_group('smart')[1][0].model_id == 'gpt-4o'
        assert app.state.wiwi.router.settings.model_group_alias['turbo'].target == 'gpt-4o'
        r = await c.post('/admin/backup/import?sections=aliases', json={'kind': 'wiwi.backup', 'version': 1, 'aliases': {'smart': None}})
        assert r.status_code == 200, r.text
        assert 'smart' not in app.state.wiwi.router.settings.model_group_alias


async def test_item14_provider_alias_id_move_and_name_collision(tmp_path):
    db = tmp_path / 't14.db'
    async with c_boot(c_make_cfg(db)) as (app, c):
        for name in ('a-prov', 'b-prov'):
            r = await c.post('/admin/providers', json={'name': name, 'provider_type': 'openai', 'base_url': 'https://x.example', 'key': 'sk-x'})
            assert r.status_code == 200, r.text
        r = await c.patch('/admin/providers/a-prov', json={'alias_id': 'shared-alias'})
        assert r.status_code == 200, r.text
        doc = {'kind': 'wiwi.backup', 'version': 1, 'providers': [{'name': 'b-prov', 'provider_type': 'openai', 'base_url': 'https://x.example', 'alias_id': 'shared-alias'}, {'name': 'a-prov', 'provider_type': 'openai', 'base_url': 'https://x.example', 'alias_id': None}]}
        r = await c.post('/admin/backup/import?sections=providers', json=doc)
        assert r.status_code == 200, r.text
        router = app.state.wiwi.router
        assert router.alias_to_provider.get('shared-alias') == 'b-prov'
        assert router.providers['b-prov'].alias_id == 'shared-alias'
        assert router.providers['a-prov'].alias_id is None
        rows = {p['name']: p['alias_id'] for p in (await app.state.wiwi.config_store.load_all())['providers']}
        assert rows['b-prov'] == 'shared-alias'
        assert rows['a-prov'] is None
        bad = {'kind': 'wiwi.backup', 'version': 1, 'providers': [{'name': 'b-prov', 'provider_type': 'openai', 'base_url': 'https://x.example', 'alias_id': 'p1'}]}
        r = await c.post('/admin/backup/import?sections=providers', json=bad)
        assert r.status_code == 400, r.text
        bad2 = {'kind': 'wiwi.backup', 'version': 1, 'providers': [{'name': 'b-prov', 'provider_type': 'openai', 'base_url': 'https://x.example', 'alias_id': 'brand-new'}, {'name': 'brand-new', 'provider_type': 'openai', 'base_url': 'https://x.example'}]}
        r = await c.post('/admin/backup/import?sections=providers', json=bad2)
        assert r.status_code == 400, r.text
    async with c_boot(c_make_cfg(db)) as (app2, _c):
        r2 = app2.state.wiwi.router
        assert r2.alias_to_provider.get('shared-alias') == 'b-prov'
        assert r2.providers['a-prov'].alias_id is None


async def test_item15_deselected_settings_does_not_reconcile_cline(tmp_path):
    db = tmp_path / 't15.db'
    extra = [ProviderDef(name='cl1', provider='cline', keys=[KeyDef(label='k', key='sk-c')])]
    doc = {'kind': 'wiwi.backup', 'version': 1, 'providers': [{'name': 'brand-new-p', 'provider_type': 'openai', 'base_url': 'https://x.example'}], 'settings': {'cline_settings:default_models': ['claude-evil']}}
    async with c_boot(c_make_cfg(db, extra_providers=extra)) as (app, c):
        r = await c.post('/admin/backup/import?dry_run=1&sections=providers', json=doc)
        assert r.status_code == 200, r.text
        body = r.json()
        assert body['sections'] == ['providers']
        assert set(body['counts']) == {'providers'}
        r = await c.post('/admin/backup/import?sections=providers', json=doc)
        assert r.status_code == 200, r.text
        res = r.json()
        assert 'settings' not in res and 'cline_default_models' not in res
        assert 'brand-new-p' in app.state.wiwi.router.providers
        assert not [g for g in app.state.wiwi.router.groups if g.startswith('cline:')]
        st = app.state.wiwi.config_store
        assert await st.get_setting('cline_settings:default_models') is None
        deps = [d for d in (await st.load_all())['deployments'] if d['group_name'].startswith('cline:')]
        assert deps == []
        plan = await bk.validate_backup(app.state.wiwi, doc, sections=('providers',))
        direct = await bk.apply_backup(app.state.wiwi, plan)
        assert 'cline_default_models' not in direct


async def test_item16_no_secrets_export_redacts_extra_headers(tmp_path):
    import orjson
    db = tmp_path / 't16.db'
    hdrs = {'Authorization': 'Bearer sk-header-secret-123', 'X-API-Key': 'api-key-secret-999', 'Cookie': 'session=cookie-secret', 'X-Custom': 'team-a'}
    extra = [ProviderDef(name='hdrprov', provider='openai', base_url='https://hdr.example/v1', extra_headers=hdrs, keys=[KeyDef(label='k', key='sk-pool')])]
    async with c_boot(c_make_cfg(db, extra_providers=extra)) as (_app, c):
        doc = (await c.get('/admin/backup')).json()
        assert doc['include_secrets'] is False
        blob = orjson.dumps(doc)
        for secret in (b'sk-header-secret-123', b'api-key-secret-999', b'cookie-secret'):
            assert secret not in blob, doc
        hp = next(p for p in doc['providers'] if p['name'] == 'hdrprov')
        assert hp['extra_headers'] == {'X-Custom': 'team-a'}
        sdoc = (await c.get('/admin/backup?include_secrets=1')).json()
        sp = next(p for p in sdoc['providers'] if p['name'] == 'hdrprov')
        assert sp['extra_headers']['Authorization'] == 'Bearer sk-header-secret-123'
        live_acct = _app.state.wiwi.router.providers['p1']
        live_acct.extra_headers = {'Authorization': 'Bearer live-target-secret', 'x-api-key': 'live-key-secret'}
        r = await c.post('/admin/backup/import?sections=providers', json=doc)
        assert r.status_code == 200, r.text
        p1_headers = _app.state.wiwi.router.providers['p1'].extra_headers
        assert p1_headers.get('Authorization') == 'Bearer live-target-secret'
        assert p1_headers.get('x-api-key') == 'live-key-secret'
    async with c_boot(c_make_cfg(db, extra_providers=extra)) as (app2, _c):
        assert app2.state.wiwi.router.providers['p1'].extra_headers['Authorization'] == 'Bearer live-target-secret'


async def test_item21_rename_provider_onto_tombstoned_name(tmp_path):
    db = tmp_path / 't21.db'
    async with c_boot(c_make_cfg(db)) as (_app, c):
        for name in ('victim', 'other'):
            r = await c.post('/admin/providers', json={'name': name, 'provider_type': 'openai', 'base_url': f'https://{name}.example', 'key': f'sk-{name}'})
            assert r.status_code == 200, r.text
            r = await c.post('/admin/model-groups/shared-grp/deployments', json={'provider': name, 'model_id': 'shared-m'})
            assert r.status_code in (200, 201), r.text
        r = await c.delete('/admin/providers/victim')
        assert r.status_code == 200, r.text
        assert 'victim' not in _app.state.wiwi.router.providers
        r = await c.patch('/admin/providers/other', json={'name': 'victim'})
        assert r.status_code == 200, r.text
        router = _app.state.wiwi.router
        assert 'other' not in router.providers
        assert router.providers['victim'].base_url == 'https://other.example'
        assert router.providers['victim'].get_key('default').secret == 'sk-other'
        assert any(d.model_id == 'shared-m' for d in router.groups['shared-grp'])
        cs = _app.state.wiwi.config_store
        await cs.add_deployment('g1', 'target2', 'm1', 1)
        await cs.delete_deployment('g1', 'target2', 'm1')
        await cs.add_key('target2', 'default', 'sk-dead', detached=True)
        await cs.add_provider('other2', 'openai', 'https://other2.example')
        await cs.add_key('other2', 'default', 'sk-live')
        await cs.add_deployment('g1', 'other2', 'm1', 2)
        await cs.update_provider('other2', new_name='target2')
    async with c_boot(c_make_cfg(db)) as (app2, _c):
        router = app2.state.wiwi.router
        assert 'other' not in router.providers and 'other2' not in router.providers
        assert router.providers['victim'].get_key('default').secret == 'sk-other'
        assert any(d.model_id == 'shared-m' for d in router.groups.get('shared-grp', []))
        assert router.providers['target2'].get_key('default').secret == 'sk-live'
        prov_rows = (await app2.state.wiwi.config_store.load_all())['providers']
        names = [p['name'] for p in prov_rows if not p['detached']]
        assert names.count('victim') == 1 and 'other' not in names


async def test_item32_section_selection_respected_in_validation(tmp_path):
    db = tmp_path / 't32.db'
    async with c_boot(c_make_cfg(db)) as (app, c):
        doc_a = {'kind': 'wiwi.backup', 'version': 1, 'keys': [{'provider_name': 'p1', 'label': 'k2', 'secret': 'sk-two', 'weight': 1, 'enabled': True}], 'prices': [{'model_id': 'm', 'providers': {'unknown-scope': {'input_cost_per_token': 1e-06}}}], 'aliases': {'gpt-4o': 'gpt-4o'}, 'users': [{'username': 'u', 'role': 'superuser'}], 'settings': {'routing_strategy': 'not-a-strategy'}}
        r = await c.post('/admin/backup/import?dry_run=1&sections=keys', json=doc_a)
        assert r.status_code == 200, r.text
        assert r.json()['counts'] == {'keys': 1}
        r = await c.post('/admin/backup/import?sections=keys', json=doc_a)
        assert r.status_code == 200, r.text
        assert app.state.wiwi.router.providers['p1'].get_key('k2') is not None
        doc_b = {'kind': 'wiwi.backup', 'version': 1, 'providers': [{'name': 'unselected-prov', 'provider_type': 'openai', 'base_url': 'https://x.example'}], 'deployments': [{'group_name': 'g-new', 'provider_name': 'unselected-prov', 'model_id': 'm-new', 'weight': 1}]}
        r = await c.post('/admin/backup/import?sections=deployments', json=doc_b)
        assert r.status_code == 400, r.text
        assert 'unselected-prov' in r.json()['error']['message']
        assert 'unselected-prov' not in app.state.wiwi.router.providers
        doc_c = {'kind': 'wiwi.backup', 'version': 1, 'providers': [{'name': 'unselected-key-prov', 'provider_type': 'openai', 'base_url': 'https://x.example'}], 'keys': [{'provider_name': 'unselected-key-prov', 'label': 'k', 'secret': 's'}]}
        r = await c.post('/admin/backup/import?sections=keys', json=doc_c)
        assert r.status_code == 400 and 'unselected-key-prov' in r.json()['error']['message'], r.text
        doc_d = {'kind': 'wiwi.backup', 'version': 1, 'providers': [{'name': 'scope-only-prov', 'provider_type': 'openai', 'base_url': 'https://x.example'}], 'prices': [{'model_id': 'm', 'providers': {'scope-only-prov': {'input_cost_per_token': 1e-06}}}]}
        r = await c.post('/admin/backup/import?sections=prices', json=doc_d)
        assert r.status_code == 400 and 'scope-only-prov' in r.json()['error']['message'], r.text
        combined = dict(doc_d)
        r = await c.post('/admin/backup/import?sections=providers,prices', json=combined)
        assert r.status_code == 200, r.text


async def test_item33_user_source_id_collision_rekeys_atomically(tmp_path):
    from wiwi.auth.users import hash_password
    db = tmp_path / 't33.db'
    doc = {'kind': 'wiwi.backup', 'version': 1, 'users': [{'id': 'u-shared', 'username': 'bob', 'password_hash': hash_password('bob-pass-12345'), 'role': 'admin', 'disabled': False}, {'id': 'u-2', 'username': 'carol', 'password_hash': hash_password('carol-pass-12345'), 'role': 'user', 'disabled': False}, {'id': 'src-alice', 'username': 'alice', 'password_hash': None, 'role': 'user', 'disabled': False}], 'vkeys': [{'id': 'vk-bob', 'key_hash': 'a' * 64, 'key_alias': 'bobs-key', 'owner_id': 'u-shared'}, {'id': 'vk-carol', 'key_hash': 'b' * 64, 'key_alias': 'carols-key', 'owner_id': 'u-2'}]}
    async with c_boot(c_make_cfg(db), raise_exc=True) as (app, c):
        eng = app.state.wiwi.users.engine
        async with eng.begin() as conn:
            await conn.execute(sa.text("INSERT INTO users (id, username, password_hash, role, disabled, created_at, updated_at) VALUES ('u-shared', 'alice', :h, 'user', 0, 1, 1)"), {'h': hash_password('alice-pass-12345')})
        r = await c.post('/admin/backup/import?sections=users,vkeys', json=doc)
        assert r.status_code == 200, r.text
        st = app.state.wiwi
        users = await st.users.list_users()
        by_name = {u['username']: u for u in users}
        assert {'alice', 'bob', 'carol'} <= set(by_name)
        alice_id = by_name['alice']['id']
        bob_id = by_name['bob']['id']
        carol_id = by_name['carol']['id']
        assert alice_id == 'u-shared'
        assert bob_id != alice_id and carol_id != bob_id and (carol_id != alice_id)
        assert by_name['bob']['role'] == 'admin'
        assert await st.users.verify('bob', 'bob-pass-12345') is not None
        assert await st.users.verify('carol', 'carol-pass-12345') is not None
        assert await st.users.verify('alice', 'alice-pass-12345') is not None
        async with eng.connect() as conn:
            owners = dict((await conn.execute(sa.text("SELECT key_alias, owner_id FROM vkeys WHERE key_alias IN ('bobs-key', 'carols-key')"))).all())
        assert owners['bobs-key'] == bob_id
        assert owners['carols-key'] == carol_id
    async with c_boot(c_make_cfg(db)) as (app2, _c):
        st2 = app2.state.wiwi
        assert await st2.users.verify('bob', 'bob-pass-12345') is not None
        assert await st2.users.verify('alice', 'alice-pass-12345') is not None
        bob_info = await st2.users.get(by_name['bob']['id'])
        assert bob_info is not None


async def test_item34_logs_import_drops_explicit_source_id(tmp_path):
    db = tmp_path / 't34.db'
    async with c_boot(c_make_cfg(db)) as (app, c):
        eng = app.state.wiwi.logs.db_sink.engine
        async with eng.begin() as conn:
            await conn.execute(sa.text("INSERT INTO request_logs (id, ts, request_id, model_group) VALUES (500, 1.0, 'existing-req', 'g')"))
        doc = {'kind': 'wiwi.backup', 'version': 1, 'logs': {'request_logs': [{'request_id': 'brand-new-req', 'id': 500, 'ts': 2.0, 'status': 200}]}}
        plan = await bk.validate_backup(app.state.wiwi, doc, sections=('logs',))
        assert 'id' not in plan['logs']['request_logs'][0]
        r = await c.post('/admin/backup/import?sections=logs', json=doc)
        assert r.status_code == 200, r.text
        assert r.json()['logs'] == 1
        async with eng.connect() as conn:
            rows = (await conn.execute(sa.text('SELECT id, request_id FROM request_logs ORDER BY id'))).all()
        assert len(rows) == 2
        new_rows = [r_ for r_ in rows if r_[1] == 'brand-new-req']
        assert len(new_rows) == 1 and new_rows[0][0] != 500


async def test_item35_prompt_cache_not_clobbered_on_merge_or_export(tmp_path):
    db = tmp_path / 't35.db'
    async with c_boot(c_make_cfg(db)) as (app, c):
        st = app.state.wiwi
        dep = st.router.groups['gpt-4o'][0]
        assert dep.prompt_cache is False
        exp = await c.get('/admin/backup?sections=deployments')
        exp_entry = exp.json()['deployments'][0]
        assert 'prompt_cache' not in exp_entry
        dep.prompt_cache = True
        await st.config_store.add_deployment('gpt-4o', 'p1', 'gpt-4o', 1, prompt_cache=True)
        for payload in ({'group_name': 'gpt-4o', 'provider_name': 'p1', 'model_id': 'gpt-4o', 'weight': 1}, {'group_name': 'gpt-4o', 'provider_name': 'p1', 'model_id': 'gpt-4o', 'prompt_cache': None}, dict(exp_entry)):
            doc = {'kind': 'wiwi.backup', 'version': 1, 'deployments': [payload]}
            r = await c.post('/admin/backup/import?sections=deployments', json=doc)
            assert r.status_code == 200, r.text
            assert dep.prompt_cache is True
            row = next(d for d in (await st.config_store.load_all())['deployments'] if d['group_name'] == 'gpt-4o')
            assert row['prompt_cache'] is True
        doc2 = (await c.get('/admin/backup?sections=deployments')).json()
        assert doc2['deployments'][0]['prompt_cache'] is True
        r = await c.post('/admin/backup/import?sections=deployments', json={'kind': 'wiwi.backup', 'version': 1, 'deployments': [{'group_name': 'gpt-4o', 'provider_name': 'p1', 'model_id': 'gpt-4o', 'prompt_cache': False}]})
        assert r.status_code == 200, r.text
        assert dep.prompt_cache is False


async def test_item13b_long_acyclic_alias_chain_allowed_in_backup(tmp_path):
    db = tmp_path / 't13b.db'
    async with c_boot(c_make_cfg(db)) as (app, c):
        chain = {f'a{i}': f'a{i + 1}' for i in range(1, 12)}
        chain['a12'] = 'gpt-4o'
        r = await c.post('/admin/aliases', json={'set': chain, 'unset': []})
        assert r.status_code == 200, r.text
        r2 = await c.post('/admin/backup/import?sections=aliases', json={'kind': 'wiwi.backup', 'version': 1, 'aliases': chain})
        assert r2.status_code == 200, r2.text
        assert app.state.wiwi.router.resolve_group('a1')[1][0].model_id == 'gpt-4o'


async def test_hard_delete_and_tombstone_reattach(tmp_path):
    import sqlalchemy as sa
    db = tmp_path / 'hard.db'
    async with c_boot(c_make_cfg(db)) as (_app, _c):
        cs = _app.state.wiwi.config_store
        await cs.add_provider('herm', 'hermes', 'https://herm.test')
        await cs.add_key('herm', 'oauth-a', 'enc-token', 1)
        await cs.delete_key('herm', 'oauth-a', hard=True)
        async with cs.engine.connect() as conn:
            n = (await conn.execute(sa.text("SELECT COUNT(*) FROM provider_keys WHERE provider_name='herm' AND label='oauth-a'"))).scalar()
        assert n == 0
        await cs.add_key('herm', 'admin-k', 'sk-1', 1)
        await cs.delete_key('herm', 'admin-k')
        await cs.add_key('herm', 'admin-k', 'sk-2', 1)
        async with cs.engine.connect() as conn:
            row = (await conn.execute(sa.text("SELECT secret, enabled, detached FROM provider_keys WHERE provider_name='herm' AND label='admin-k'"))).first()
        assert row == ('sk-2', 1, 0)



# Batch D


'Regression tests for router fixes (items 10, 22, 23, 30, 31, 38, 36).'


d_MASTER = 'sk-master-reg-d'


d_AUTH = {'Authorization': f'Bearer {d_MASTER}'}


def _d_client(app) -> httpx.AsyncClient:
    return httpx.AsyncClient(transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url='http://test')


def _d_base_config(db_url: str, **kw) -> WiwiConfig:
    return WiwiConfig(general_settings=GeneralSettings(master_key=d_MASTER, database_url=db_url), router_settings=RouterSettings(num_retries=0), **kw)


async def test_item10_partial_pricing_put_persists_merged_entry(tmp_path):
    db = tmp_path / 'pricing.db'
    db_url = f'sqlite+aiosqlite:///{db}'
    app1 = create_app(_d_base_config(db_url))
    async with LifespanManager(app1), _d_client(app1) as c:
        r1 = await c.put('/admin/pricing/m-full', headers=d_AUTH, json={'input_per_1m': 2.0, 'output_per_1m': 6.0, 'cache_read_per_1m': 0.5, 'cache_creation_per_1m': 2.5, 'max_input_tokens': 128000, 'max_output_tokens': 8192, 'mode': 'chat'})
        assert r1.status_code == 200, r1.text
        r2 = await c.put('/admin/pricing/m-full?provider=openai', headers=d_AUTH, json={'input_per_1m': 1.0, 'output_per_1m': 3.0})
        assert r2.status_code == 200, r2.text
        r3 = await c.put('/admin/pricing/m-full', headers=d_AUTH, json={'input_per_1m': 4.0, 'output_per_1m': 12.0})
        assert r3.status_code == 200, r3.text
    app2 = create_app(_d_base_config(db_url))
    async with LifespanManager(app2), _d_client(app2) as c:
        resp = await c.get('/admin/pricing', headers=d_AUTH)
        assert resp.status_code == 200, resp.text
        models = {m['model_id']: m for m in resp.json()['models']}
        entry = models['m-full']
        assert entry['input_per_1m'] == 4.0
        assert entry['output_per_1m'] == 12.0
        assert entry['cache_read_per_1m'] == 0.5
        assert entry['cache_creation_per_1m'] == 2.5
        assert entry['max_input_tokens'] == 128000
        assert entry['max_output_tokens'] == 8192
        assert entry['mode'] == 'chat'
        scopes = {s['provider']: s for s in entry.get('scopes', [])}
        assert scopes['openai']['input_per_1m'] == 1.0


async def test_item22_import_persists_yaml_provider_overrides(tmp_path):
    db = tmp_path / 'import_yaml.db'
    db_url = f'sqlite+aiosqlite:///{db}'

    def cfg() -> WiwiConfig:
        return _d_base_config(db_url, providers=[ProviderDef(name='p1', provider='openai', base_url='https://yaml.example.com/v1', enabled=True, keys=[KeyDef(label='k1', key='sk-yaml-original')])])
    app1 = create_app(cfg())
    async with LifespanManager(app1), _d_client(app1) as c:
        r = await c.post('/admin/providers/import', headers=d_AUTH, json={'providers': [{'name': 'p1', 'provider_type': 'openai', 'base_url': 'https://imported.example.com/v1', 'enabled': False, 'keys': [{'label': 'k1', 'secret': 'sk-imported-secret'}]}]})
        assert r.status_code == 200, r.text
        r2 = await c.post('/admin/providers/import', headers=d_AUTH, json={'providers': [{'name': 'p1', 'provider_type': 'openai', 'enabled': True, 'keys': [{'label': 'k1', 'secret': 'sk-imported-secret-2'}]}]})
        assert r2.status_code == 200, r2.text
    app2 = create_app(cfg())
    async with LifespanManager(app2):
        st = app2.state.wiwi
        acct = st.router.providers['p1']
        assert acct.base_url == 'https://imported.example.com/v1'
        assert acct.enabled is True
        assert acct.get_key('k1').secret == 'sk-imported-secret-2'


async def test_item23_import_rejects_int64_weight_overflow(tmp_path):
    db = tmp_path / 'import_weight.db'
    db_url = f'sqlite+aiosqlite:///{db}'
    app = create_app(_d_base_config(db_url))
    async with LifespanManager(app), _d_client(app) as c:
        for field, bad in (('dep', 10 ** 30), ('dep', '1' + '0' * 30), ('key', 10 ** 30)):
            dep_w = bad if field == 'dep' else 1
            key_w = bad if field == 'key' else 1
            r = await c.post('/admin/providers/import', headers=d_AUTH, json={'providers': [{'name': 'pbig', 'provider_type': 'openai', 'base_url': 'https://pbig.example.com/v1', 'keys': [{'label': 'k', 'secret': 'sk-big', 'weight': key_w}], 'deployments': [{'group_name': 'gbig', 'model_id': 'm', 'weight': dep_w}]}]})
            assert r.status_code == 400, (field, r.status_code, r.text)
            st = app.state.wiwi
            assert 'pbig' not in st.router.providers
            assert 'gbig' not in st.router.groups
        ok = await c.post('/admin/providers/import', headers=d_AUTH, json={'providers': [{'name': 'pnorm', 'provider_type': 'openai', 'base_url': 'https://pnorm.example.com/v1', 'keys': [{'label': 'k', 'secret': 'sk-ok', 'weight': 0}], 'deployments': [{'group_name': 'gnorm', 'model_id': 'm', 'weight': 0}]}]})
        assert ok.status_code == 200, ok.text
        assert st.router.groups['gnorm'][0].weight == 1


async def test_item23_import_persists_before_mutating_router(tmp_path):
    db = tmp_path / 'import_order.db'
    db_url = f'sqlite+aiosqlite:///{db}'
    app = create_app(_d_base_config(db_url))
    async with LifespanManager(app), _d_client(app) as c:
        st = app.state.wiwi
        cs = st.config_store

        async def _boom(gname, pname, mid, w=1, **kw):
            raise RuntimeError('simulated db write failure')
        cs.add_deployment = _boom
        r = await c.post('/admin/providers/import', headers=d_AUTH, json={'providers': [{'name': 'pbig', 'provider_type': 'openai', 'base_url': 'https://pbig.example.com/v1', 'keys': [{'label': 'k', 'secret': 'sk-big'}], 'deployments': [{'group_name': 'gbig', 'model_id': 'm', 'weight': 3}]}]})
        assert r.status_code >= 500, (r.status_code, r.text)
        assert 'gbig' not in st.router.groups, 'unpersisted group left live in router'
        assert ('pbig' in st.router.providers) == ('pbig' in (await cs.load_all())['providers'][0]['name'] if (await cs.load_all())['providers'] else False)
        deps_rows = (await cs.load_all())['deployments']
        assert all(d['group_name'] != 'gbig' for d in deps_rows)


async def test_item30_provider_patch_collision_guards(tmp_path):
    db = tmp_path / 'patch_collisions.db'
    db_url = f'sqlite+aiosqlite:///{db}'
    app = create_app(_d_base_config(db_url))
    async with LifespanManager(app), _d_client(app) as c:
        for name, alias in (('p1', 'shared-alias'), ('p2', None)):
            body = {'name': name, 'provider_type': 'openai', 'base_url': 'https://api.example.com/v1', 'key': f'sk-{name}'}
            if alias:
                body['alias_id'] = alias
            r = await c.post('/admin/providers', headers=d_AUTH, json=body)
            assert r.status_code == 200, r.text
        st = app.state.wiwi
        before_aliases = dict(st.router.alias_to_provider)
        r = await c.patch('/admin/providers/p2', headers=d_AUTH, json={'name': 'shared-alias'})
        assert r.status_code == 409, r.text
        assert 'p2' in st.router.providers
        assert 'shared-alias' not in st.router.providers
        assert st.router.alias_to_provider == before_aliases
        r = await c.patch('/admin/providers/p2', headers=d_AUTH, json={'alias_id': 'p1'})
        assert r.status_code == 409, r.text
        assert 'is the name of an existing' in r.json()['error']['message']
        assert st.router.alias_to_provider == before_aliases
        assert st.router.providers['p2'].alias_id is None
        r = await c.post('/admin/providers', headers=d_AUTH, json={'name': 'p3', 'provider_type': 'openai', 'base_url': 'https://api.example.com/v1', 'key': 'sk-p3', 'alias_id': 'p1'})
        assert r.status_code == 409, r.text
        r = await c.patch('/admin/providers/p2', headers=d_AUTH, json={'name': 'p2-new', 'alias_id': 'p2-alias'})
        assert r.status_code == 200, r.text
        assert 'p2-new' in st.router.providers and 'p2' not in st.router.providers
        assert st.router.alias_to_provider['p2-alias'] == 'p2-new'
        r = await c.patch('/admin/providers/p1', headers=d_AUTH, json={'alias_id': 'shared-alias'})
        assert r.status_code == 200, r.text


async def test_item31_patch_weights_handles_slashes_in_names(tmp_path):
    db = tmp_path / 'slash_weights.db'
    db_url = f'sqlite+aiosqlite:///{db}'
    app1 = create_app(_d_base_config(db_url))
    async with LifespanManager(app1), _d_client(app1) as c:
        r = await c.post('/admin/providers', headers=d_AUTH, json={'name': 'team/p', 'provider_type': 'openai', 'base_url': 'https://api.example.com/v1', 'key': 'sk-tp'})
        assert r.status_code == 200, r.text
        r = await c.post('/admin/model-groups/grp-slash/deployments', headers=d_AUTH, json={'group': 'grp-slash', 'provider': 'team/p', 'model_id': 'm/x', 'weight': 1})
        assert r.status_code == 201, r.text
        r = await c.patch('/admin/model-groups/grp-slash', headers=d_AUTH, json={'weights': {'team/p/m/x': 7}})
        assert r.status_code == 200, r.text
        st1 = app1.state.wiwi
        all_data = await st1.config_store.load_all()
        rows = {(d['provider_name'], d['model_id']): d['weight'] for d in all_data['deployments'] if d['group_name'] == 'grp-slash'}
        assert rows == {('team/p', 'm/x'): 7}, rows
    app2 = create_app(_d_base_config(db_url))
    async with LifespanManager(app2):
        deps = app2.state.wiwi.router.groups['grp-slash']
        assert len(deps) == 1 and deps[0].weight == 7


async def test_item38_add_deployment_rejects_model_group_alias_name(tmp_path):
    db = tmp_path / 'alias_group.db'
    db_url = f'sqlite+aiosqlite:///{db}'
    cfg = WiwiConfig(providers=[ProviderDef(name='p1', provider='openai', base_url='https://api.example.com/v1', keys=[KeyDef(label='a', key='sk-a')])], model_list=[ModelEntry(model_name='real-grp', wiwi_params=DeploymentParams(provider='p1', model='m1'))], router_settings=RouterSettings(num_retries=0, model_group_alias={'shared': 'real-grp'}), general_settings=GeneralSettings(master_key=d_MASTER, database_url=db_url))
    app = create_app(cfg)
    async with LifespanManager(app), _d_client(app) as c:
        st = app.state.wiwi
        r = await c.post('/admin/model-groups/shared/deployments', headers=d_AUTH, json={'group': 'shared', 'provider': 'p1', 'model_id': 'm-new'})
        assert r.status_code == 400, (r.status_code, r.text)
        assert 'alias' in r.json()['error']['message'].lower()
        assert 'shared' not in st.router.groups
        data = await st.config_store.load_all()
        assert all(d['group_name'] != 'shared' for d in data['deployments'])
        r2 = await c.post('/admin/model-groups/real-grp/deployments', headers=d_AUTH, json={'group': 'shared', 'provider': 'p1', 'model_id': 'm-new'})
        assert r2.status_code == 400, (r2.status_code, r2.text)
        assert 'shared' not in st.router.groups
        ok = await c.post('/admin/model-groups/real-grp/deployments', headers=d_AUTH, json={'group': 'real-grp', 'provider': 'p1', 'model_id': 'm-new'})
        assert ok.status_code == 201, ok.text


async def test_item36_pricing_max_tokens_int64_overflow(tmp_path):
    db = tmp_path / 'pricing_overflow.db'
    db_url = f'sqlite+aiosqlite:///{db}'
    app = create_app(_d_base_config(db_url))
    async with LifespanManager(app), _d_client(app) as c:
        for field in ('max_input_tokens', 'max_output_tokens'):
            r = await c.put('/admin/pricing/overflow-m', headers=d_AUTH, json={'input_per_1m': 1, 'output_per_1m': 1, field: 10 ** 30})
            assert r.status_code == 400, (field, r.status_code, r.text)
        assert 'overflow-m' not in app.state.wiwi.cost.prices
        ok = await c.put('/admin/pricing/overflow-m', headers=d_AUTH, json={'input_per_1m': 1, 'output_per_1m': 1, 'max_input_tokens': 200000, 'max_output_tokens': 8192})
        assert ok.status_code == 200, ok.text
        assert ok.json()['max_input_tokens'] == 200000



# Batch E


'Regression tests for wiwi server/services, server/routers and hermes_oauth fixes.'


e_MASTER = 'sk-master-reg-e-123456'


e_H = {'Authorization': f'Bearer {e_MASTER}'}


def _e_cfg(tmp_path, **kw) -> WiwiConfig:
    return WiwiConfig(providers=kw.pop('providers', []), model_list=kw.pop('model_list', []), general_settings=GeneralSettings(master_key=e_MASTER, database_url=f'sqlite+aiosqlite:///{tmp_path}/db.sqlite'), **kw)


@contextlib.asynccontextmanager
async def _e_running(tmp_path, **kw):
    app = create_app(_e_cfg(tmp_path, **kw))
    async with LifespanManager(app), httpx.AsyncClient(transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url='http://t', timeout=10.0) as admin, httpx.AsyncClient(transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url='http://t', timeout=10.0) as user:
        yield (app, admin, user)


async def _e_signup_login(user: httpx.AsyncClient, username: str) -> None:
    r = await user.post('/auth/signup', json={'username': username, 'password': 'password123'})
    assert r.status_code in (200, 201), r.text
    r = await user.post('/auth/login', json={'username': username, 'password': 'password123'})
    assert r.status_code == 200, r.text


async def test_17_non_admin_cannot_self_assign_priority_lane_on_generate(tmp_path):
    lanes = {'interactive': 0.8, 'bulk': 0.2}
    async with _e_running(tmp_path, router_settings=RouterSettings(priority_lanes=lanes, default_lane='bulk')) as (_app, admin, user):
        await _e_signup_login(user, 'alice')
        r = await user.post('/admin/keys/generate', json={'name': 'lane-bypass', 'priority': 'interactive'})
        assert r.status_code == 403, r.text
        listed = (await user.get('/admin/keys')).json()['keys']
        assert all(k['alias'] != 'lane-bypass' for k in listed)
        ok = await user.post('/admin/keys/generate', json={'name': 'plain'})
        assert ok.status_code == 200, ok.text
        ares = await admin.post('/admin/keys/generate', json={'name': 'admin-lane', 'priority': 'interactive'}, headers=e_H)
        assert ares.status_code == 200, ares.text
        akeys = (await admin.get('/admin/keys', headers=e_H)).json()['keys']
        row = next(k for k in akeys if k['id'] == ares.json()['id'])
        assert row['priority'] == 'interactive'


@pytest.mark.parametrize('iteration', range(3))
async def test_18_concurrent_playground_requests_mint_one_shared_key(tmp_path, iteration):
    async with _e_running(tmp_path) as (app, _admin, user):
        await _e_signup_login(user, f'pguser{iteration}')
        auth_svc = app.state.wiwi.auth
        orig_count = auth_svc.count_keys

        async def slow_count(*args, **kwargs):
            result = await orig_count(*args, **kwargs)
            if kwargs.get('alias') == 'playground' or (len(args) > 1 and args[1] == 'playground'):
                await asyncio.sleep(0.01)
            return result
        with patch.object(auth_svc, 'count_keys', side_effect=slow_count):
            rs = await asyncio.gather(*[user.post('/auth/playground-key') for _ in range(20)])
        assert {r.status_code for r in rs} == {200}
        plains = {r.json()['key'] for r in rs}
        assert len(plains) == 1
        import sqlalchemy as sa
        async with app.state.wiwi.auth.engine.connect() as conn:
            total_rows = (await conn.execute(sa.text("SELECT COUNT(*) FROM vkeys WHERE key_alias='playground'"))).scalar_one()
        assert total_rows == 1


def _e_cline_code(access: str='acc-new-1234567890') -> str:
    payload = {'accessToken': access, 'refreshToken': 'ref-new', 'email': 'u@x.io', 'expiresAt': '2030-01-01T00:00:00.000Z'}
    return base64.b64encode(json.dumps(payload).encode()).decode()


async def test_19_cline_oauth_rejects_non_cline_providers(tmp_path):
    provs = [ProviderDef(name='openai-prov', provider='openai', base_url='https://api.openai.com/v1', keys=[KeyDef(label='default', key='sk-original-openai')]), ProviderDef(name='cline-prov', provider='cline', base_url='https://api.cline.bot/api/v1', keys=[KeyDef(label='default', key='workos:stale-token')])]
    async with _e_running(tmp_path, providers=provs) as (app, admin, _user):
        st = app.state.wiwi
        r = await admin.post('/admin/cline/oauth/connect', json={'provider': 'openai-prov', 'code': _e_cline_code()}, headers=e_H)
        assert r.status_code == 400, r.text
        acct = st.router.providers['openai-prov']
        assert acct.keys[0].secret == 'sk-original-openai'
        assert await st.config_store.get_key_secret('openai-prov', 'default') in (None, 'sk-original-openai')
        assert await st.config_store.get_setting('cline_oauth:openai-prov') is None
        r2 = await admin.post('/admin/cline/oauth/auto-connect', json={'provider': 'openai-prov'}, headers=e_H)
        assert r2.status_code == 400, r2.text
        assert not any(s.get('provider') == 'openai-prov' for s in st.oauth_pending.values())
        ac = await admin.post('/admin/cline/oauth/auto-connect', json={'provider': 'cline-prov'}, headers=e_H)
        assert ac.status_code == 200, ac.text
        st.router.providers['cline-prov'].provider_type = 'openai'
        cb = await admin.get('/cline/oauth/callback', params={'code': _e_cline_code(), 'state': ac.json()['state']}, follow_redirects=False)
        assert cb.status_code == 302
        assert 'cline_error=' in cb.headers['location']
        assert st.router.providers['cline-prov'].keys[0].secret == 'workos:stale-token'
        st.router.providers['cline-prov'].provider_type = 'cline'
        ok = await admin.post('/admin/cline/oauth/connect', json={'provider': 'cline-prov', 'code': _e_cline_code('acc-happy-999')}, headers=e_H)
        assert ok.status_code == 200, ok.text
        assert st.router.providers['cline-prov'].keys[0].secret == 'acc-happy-999'


class _e_FakeResp:

    def __init__(self, status_code: int, payload, *, bad_json: bool=False):
        self.status_code = status_code
        self._payload = payload
        self._bad_json = bad_json

    def raise_for_status(self):
        if self.status_code >= 400:
            raise httpx.HTTPStatusError(f'HTTP {self.status_code}', request=None, response=None)

    def json(self):
        if self._bad_json:
            raise ValueError('Expecting value: malformed json')
        return self._payload


def _e_fake_client_cls(responses, posts: list):

    class _C:

        def __init__(self, *a, **k):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def post(self, url, data=None, headers=None):
            posts.append({'url': url, 'data': data})
            return responses[len(posts) - 1] if len(posts) <= len(responses) else responses[-1]
    return _C


@pytest.mark.parametrize('first_resp', [_e_FakeResp(400, {'error': 'slow_down'}), _e_FakeResp(429, {'error': 'rate_limited'}), _e_FakeResp(503, {'error': 'temporarily_unavailable'}), _e_FakeResp(408, {})])
def test_20_unit_poll_token_single_poll_transient_returns_promptly(monkeypatch, first_resp):
    posts: list = []
    sleeps: list = []
    responses = [first_resp, _e_FakeResp(200, {'access_token': 'tok'})]

    def _no_sleep(s):
        sleeps.append(s)
        raise AssertionError(f'unexpected sleep({s}) during single_poll')
    monkeypatch.setattr(hermes_oauth.httpx, 'Client', _e_fake_client_cls(responses, posts))
    monkeypatch.setattr(hermes_oauth.time, 'sleep', _no_sleep)
    out = hermes_oauth.poll_token('dev-1', single_poll=True)
    assert out is None
    assert len(posts) == 1
    assert sleeps == []


def test_20_unit_poll_token_multi_poll_unchanged(monkeypatch):
    posts: list = []
    sleeps: list = []
    responses = [_e_FakeResp(503, {'error': 'temporarily_unavailable'}), _e_FakeResp(400, {'error': 'authorization_pending'}), _e_FakeResp(200, {'access_token': 'tok-ok'})]
    monkeypatch.setattr(hermes_oauth.httpx, 'Client', _e_fake_client_cls(responses, posts))
    monkeypatch.setattr(hermes_oauth.time, 'sleep', lambda s: sleeps.append(s))
    out = hermes_oauth.poll_token('dev-1', single_poll=False, poll_interval=2)
    assert out == {'access_token': 'tok-ok'}
    assert len(posts) == 3
    assert sleeps == [4, 2]


async def test_20_route_poll_transient_503_returns_pending_without_loop(tmp_path):
    provs = [ProviderDef(name='hm', provider='hermes', base_url='https://inference.hermes.ai/v1', keys=[KeyDef(label='k1', key='raw-hermes-key')])]
    device = {'device_code': 'dev-1', 'user_code': 'U', 'verification_uri': 'https://v', 'verification_uri_complete': 'https://v?u', 'expires_in': 600, 'interval': 5}
    posts: list = []
    sleeps: list = []
    responses = [_e_FakeResp(503, {'error': 'temporarily_unavailable'})] * 10
    with patch.object(hermes_oauth, 'request_device_code', return_value=device), patch.object(hermes_oauth.httpx, 'Client', _e_fake_client_cls(responses, posts)), patch.object(hermes_oauth.time, 'sleep', lambda s: (_ for _ in ()).throw(AssertionError(f'unexpected sleep({s}) in /poll'))):
        async with _e_running(tmp_path, providers=provs) as (_app, admin, _u):
            r0 = await admin.post('/admin/hermes/oauth/device-code?provider=hm', headers=e_H)
            assert r0.status_code == 200, r0.text
            token = r0.json()['state']
            r = await admin.post('/admin/hermes/oauth/poll', json={'state': token}, headers=e_H)
            assert r.status_code == 200, r.text
            assert r.json() == {'pending': True}
            assert len(posts) == 1
            assert sleeps == []
            assert token in _app.state.wiwi.oauth_pending


async def _e_sse_gen(sse: SSEBroadcastSink):
    state = SimpleNamespace(logs=SimpleNamespace(sse=sse), shutdown_event=asyncio.Event())
    router = admin_logs_router.make_router(state, _err=lambda s, t, m, r: None)
    ep = next(r.endpoint for r in router.routes if r.path == '/admin/stream')
    req = SimpleNamespace(headers={}, is_disconnected=lambda: False)
    resp = await ep(request=req, actor=None)
    return resp.body_iterator


@contextlib.contextmanager
def _e_track_tasks():
    created: list[asyncio.Task] = []
    orig = asyncio.create_task

    def rec(coro):
        t = orig(coro)
        created.append(t)
        return t
    with patch.object(asyncio, 'create_task', rec):
        yield created


async def _e_drain_cleanup(tasks: list[asyncio.Task], sse: SSEBroadcastSink):
    for t in tasks:
        if not t.done():
            t.cancel()
    await asyncio.gather(*tasks, return_exceptions=True)
    for stream in ('request', 'proxy'):
        for q in list(sse._subs[stream]):
            await sse.unsubscribe(stream, q)
    await asyncio.sleep(0.02)


async def test_24_sse_close_after_first_chunk_unsubscribes_and_finishes_tasks():
    sse = SSEBroadcastSink()
    try:
        with _e_track_tasks() as created:
            agen = await _e_sse_gen(sse)
            assert await agen.__anext__() == b': connected\n\n'
            await agen.aclose()
        await asyncio.sleep(0.02)
        assert (len(sse._subs['request']), len(sse._subs['proxy'])) == (0, 0)
        assert [t for t in created if not t.done()] == []
    finally:
        await _e_drain_cleanup(locals().get('created', []), sse)


async def test_24_sse_cancel_mid_wait_leaves_no_tasks_or_subs():
    sse = SSEBroadcastSink()
    try:
        with _e_track_tasks() as created:
            agen = await _e_sse_gen(sse)
            await agen.__anext__()
            pull = asyncio.create_task(agen.__anext__())
            await asyncio.sleep(0.03)
            pull.cancel()
            with contextlib.suppress(asyncio.CancelledError, StopAsyncIteration):
                await pull
        await asyncio.sleep(0.03)
        assert (len(sse._subs['request']), len(sse._subs['proxy'])) == (0, 0)
        assert [t for t in created if not t.done()] == []
    finally:
        await _e_drain_cleanup(locals().get('created', []), sse)


async def test_25_sse_combined_queue_is_bounded_under_slow_consumer():
    sse = SSEBroadcastSink()
    try:
        with _e_track_tasks() as created:
            agen = await _e_sse_gen(sse)
            await agen.__anext__()
            pull = asyncio.create_task(agen.__anext__())
            await asyncio.sleep(0.03)
            for i in range(5000):
                await sse.publish('request', LogEvent(stream='request', ts=time.time(), request_id=f'r{i}'))
                if i % 5 == 0:
                    await asyncio.sleep(0)
            await asyncio.sleep(0.05)
            combined = agen.ag_frame.f_locals['combined']
            assert combined.qsize() <= combined.maxsize
            assert combined.qsize() <= 1000
            pull.cancel()
            with contextlib.suppress(asyncio.CancelledError, StopAsyncIteration):
                await pull
            await agen.aclose()
        await asyncio.sleep(0.03)
        assert (len(sse._subs['request']), len(sse._subs['proxy'])) == (0, 0)
        assert [t for t in created if not t.done()] == []
    finally:
        await _e_drain_cleanup(locals().get('created', []), sse)


async def test_37_disable_key_without_body_defaults_to_disabled(tmp_path):
    async with _e_running(tmp_path) as (_app, admin, user):
        kid = (await admin.post('/admin/keys/generate', json={}, headers=e_H)).json()['id']
        r = await admin.post(f'/admin/keys/{kid}/disable', headers=e_H)
        assert r.status_code == 200, r.text
        assert r.json() == {'key_id': kid, 'disabled': True}
        rows = (await admin.get('/admin/keys', headers=e_H)).json()['keys']
        assert next(k for k in rows if k['id'] == kid)['disabled'] is True
        r2 = await admin.post(f'/admin/keys/{kid}/disable', json={'disabled': False}, headers=e_H)
        assert r2.status_code == 200 and r2.json()['disabled'] is False
        r3 = await admin.post(f'/admin/keys/{kid}/disable', json={}, headers=e_H)
        assert r3.status_code == 200 and r3.json()['disabled'] is True
        await _e_signup_login(user, 'keyowner')
        own_id = (await user.post('/admin/keys/generate', json={'name': 'own'})).json()['id']
        own_r = await user.post(f'/admin/keys/{own_id}/disable')
        assert own_r.status_code == 200 and own_r.json()['disabled'] is True
        other_r = await user.post(f'/admin/keys/{kid}/disable')
        assert other_r.status_code == 403


_e_DEVICE_FULL = {'device_code': 'dev-xyz', 'user_code': 'WXYZ-1234', 'verification_uri': 'https://portal.nousresearch.com/device', 'verification_uri_complete': 'https://portal.nousresearch.com/device?user_code=WXYZ-1234', 'expires_in': 600, 'interval': 5}


async def _e_assert_no_hermes_orphan(app, name: str) -> None:
    import sqlalchemy as sa
    st = app.state.wiwi
    assert name not in st.router.providers
    cs = st.config_store
    all_cfg = await cs.load_all()
    assert all(p['name'] != name for p in all_cfg['providers'])
    async with cs.engine.begin() as conn:
        n_keys = (await conn.execute(sa.text('SELECT COUNT(*) FROM provider_keys WHERE provider_name=:n'), {'n': name})).scalar_one()
    assert n_keys == 0
    assert not any(s.get('provider') == name for s in st.oauth_pending.values())


async def test_39_device_code_missing_fields_leaves_no_orphan(tmp_path):
    with patch.object(hermes_oauth, 'request_device_code', return_value={'device_code': 'd', 'user_code': 'u'}):
        async with _e_running(tmp_path) as (app, admin, _u):
            r = await admin.post('/admin/hermes/oauth/device-code?provider=brand-new-hm', headers=e_H)
            assert r.status_code == 502, r.text
            await _e_assert_no_hermes_orphan(app, 'brand-new-hm')


async def test_39_device_code_real_helper_incomplete_payload_502_no_orphan(tmp_path):
    posts: list = []
    responses = [_e_FakeResp(200, {'device_code': 'd', 'user_code': 'u'})]
    with patch.object(hermes_oauth.httpx, 'Client', _e_fake_client_cls(responses, posts)):
        async with _e_running(tmp_path) as (app, admin, _u):
            r = await admin.post('/admin/hermes/oauth/device-code?provider=brand-new-autherr', headers=e_H)
            assert r.status_code == 502, r.text
            await _e_assert_no_hermes_orphan(app, 'brand-new-autherr')


async def test_39_device_code_malformed_json_502_no_orphan(tmp_path):
    posts: list = []
    responses = [_e_FakeResp(200, None, bad_json=True)]
    with patch.object(hermes_oauth.httpx, 'Client', _e_fake_client_cls(responses, posts)):
        async with _e_running(tmp_path) as (app, admin, _u):
            r = await admin.post('/admin/hermes/oauth/device-code?provider=brand-new-json', headers=e_H)
            assert r.status_code == 502, r.text
            await _e_assert_no_hermes_orphan(app, 'brand-new-json')


@pytest.mark.parametrize('bad_interval', ['not-an-int', 0, -2, None])
async def test_39_device_code_bad_interval_502_no_orphan(tmp_path, bad_interval):
    bad = {**_e_DEVICE_FULL, 'interval': bad_interval}
    with patch.object(hermes_oauth, 'request_device_code', return_value=bad):
        async with _e_running(tmp_path) as (app, admin, _u):
            r = await admin.post('/admin/hermes/oauth/device-code?provider=brand-new-iv', headers=e_H)
            assert r.status_code == 502, r.text
            await _e_assert_no_hermes_orphan(app, 'brand-new-iv')


async def test_39_device_code_happy_path_still_bootstraps(tmp_path):
    with patch.object(hermes_oauth, 'request_device_code', return_value=_e_DEVICE_FULL):
        async with _e_running(tmp_path) as (app, admin, _u):
            r = await admin.post('/admin/hermes/oauth/device-code?provider=brand-new-ok', headers=e_H)
            assert r.status_code == 200, r.text
            assert r.json()['user_code'] == 'WXYZ-1234'
            assert 'brand-new-ok' in app.state.wiwi.router.providers


async def test_36_key_rpm_tpm_int64_overflow_returns_400(tmp_path):
    huge = 10 ** 30
    async with _e_running(tmp_path) as (_app, admin, _u):
        kid = (await admin.post('/admin/keys/generate', json={}, headers=e_H)).json()['id']
        for field in ('rpm', 'tpm'):
            r = await admin.patch(f'/admin/keys/{kid}', json={field: huge}, headers=e_H)
            assert r.status_code == 400, f'{field}: {r.status_code} {r.text}'
            r2 = await admin.post('/admin/keys/generate', json={'name': 'big', field: huge}, headers=e_H)
            assert r2.status_code == 400, f'create {field}: {r2.status_code}'
        ok = await admin.patch(f'/admin/keys/{kid}', json={'rpm': 120}, headers=e_H)
        assert ok.status_code == 200 and ok.json()['key']['rpm'] == 120


async def test_36_admin_logs_huge_offset_returns_200_for_master_and_user(tmp_path):
    huge = 10 ** 30
    async with _e_running(tmp_path) as (_app, admin, user):
        r = await admin.get('/admin/logs/requests', params={'offset': str(huge), 'limit': '10'}, headers=e_H)
        assert r.status_code == 200, r.text
        assert isinstance(r.json()['logs'], list)
        await _e_signup_login(user, 'logviewer')
        await user.post('/admin/keys/generate', json={'name': 'k'})
        ur = await user.get('/admin/logs/requests', params={'offset': str(huge), 'limit': '10'})
        assert ur.status_code == 200, ur.text
        assert isinstance(ur.json()['logs'], list)


async def test_cancel_after_success_spend_does_not_double_charge(tmp_path):
    from wiwi.ir import types as ir

    async with b_running_app(b_make_cfg(tmp_path, store=True)) as (app, c):
        st = app.state.wiwi
        gw = st.gateways['chat']
        r = await c.put('/admin/pricing/gpt-4o', headers=b_AUTH,
                        json={'input_per_1m': 1.0, 'output_per_1m': 2.0})
        assert r.status_code == 200, r.text
        r = await c.post('/admin/keys/generate', headers=b_AUTH,
                         json={'name': 'k', 'max_budget': 10.0})
        sk = r.json()['key']

        async def complete_once(ctx):
            ctx.usage = ir.Usage(prompt_tokens=100, completion_tokens=50)
            ctx.cost = 0.002
            return ir.AssistantTurn(text='ok', usage=ctx.usage)

        gw.complete = complete_once

        async def cancelled_put(*args, **kwargs):
            # Cancellation lands AFTER record_spend on the success path.
            raise asyncio.CancelledError()

        st.response_store.put = cancelled_put
        with pytest.raises(asyncio.CancelledError):
            await c.post('/v1/responses',
                         json={'model': 'gpt-4o', 'input': 'hi'},
                         headers={'Authorization': f'Bearer {sk}'})
        info = await st.auth.authenticate(sk)
        assert abs(info.spend_to_date - 0.002) < 1e-09, info.spend_to_date
        assert info.budget_reserved == 0.0, info.budget_reserved


async def test_admin_stream_anyio_level_cancel_still_unsubscribes():
    import anyio

    sse = SSEBroadcastSink()
    it = await _e_sse_gen(sse)
    with anyio.CancelScope() as scope:
        first = await it.__anext__()
        assert first == b': connected\n\n'
        scope.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await it.__anext__()
    await it.aclose()
    assert len(sse._subs['request']) == 0, sse._subs
    assert len(sse._subs['proxy']) == 0, sse._subs


@pytest.mark.parametrize('args,expected', [
    ({'query': None, 'pattern': 'w.*'}, 'w.*'),
    ({'query': 5, 'pattern': 'w.*'}, 'w.*'),
    ({'query': 'q', 'pattern': 'w.*'}, 'q'),
    ({'query': None}, ''),
    ({}, ''),
])
def test_tool_search_query_extraction_guards_non_string_query(args, expected):
    from wiwi.wire.openai_responses import _query_from_args
    assert _query_from_args(args, True) == expected
    assert _query_from_args(args, False) == (args['query'] if isinstance(args.get('query'), str) else '')
