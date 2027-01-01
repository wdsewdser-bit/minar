import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  discoveredModels,
  parseExtraBody,
  parseModelExtraBody,
  providerPayload,
  savedProviderDraft,
  validateProviderDraft,
} from '../../../web/src/features/providers/providerDraft.ts'
import { createProviderProps } from '../components/settings/providerProps.ts'
import { language } from '../theme/i18n.ts'

function fixture() {
  let allowed = true
  let supported = true
  let items = []
  const calls = []
  const result = {
    deleted: false,
    confirmation_required: true,
    references: [{ kind: 'session', session_id: 'existing' }],
  }
  const controller = {
    providers: () => items,
    canCall(method, scope) {
      return supported && (scope !== 'manage' || allowed)
    },
    checkProvider: async (id) => {
      calls.push(['provider.check', { provider_id: id }])
    },
    saveProvider: async (provider) => {
      calls.push(['provider.save', { provider }])
      items = [
        { provider_id: provider.id, available: true, reason: '', models: provider.custom_models },
      ]
    },
    deleteProvider: async (provider_id, force) => {
      calls.push(['provider.delete', { provider_id, force }])
      return force ? { deleted: true, confirmation_required: false, references: [] } : result
    },
    accountAction: async (method, params) => {
      calls.push([method, params])
      return { login_state: 'idle', accounts: [] }
    },
    refreshProviders: async () => {
      calls.push(['refreshProviders'])
    },
    loadClaudeChannel: async () => {
      calls.push(['claude.channel.get'])
      return 'sdk'
    },
    saveClaudeChannel: async (channel) => {
      calls.push(['claude.channel.set', { channel }])
      return channel
    },
  }
  return {
    controller,
    calls,
    result,
    setAllowed: (value) => {
      allowed = value
    },
    setSupported: (value) => {
      supported = value
    },
    setItems: (value) => {
      items = value
    },
  }
}

test('stock provider drafts keep encrypted secrets write-only and carry model and request parameters exactly', async () => {
  const f = fixture()
  const props = createProviderProps(f.controller)
  const old = {
    provider_id: 'my-api',
    kind: 'responses',
    base_url: 'https://example.invalid/v1',
    api_key_env: '',
    key_source: 'direct',
    key_set: true,
    discover_models: true,
    models: ['existing', 'manual'],
    custom_models: ['manual'],
    extra_body: { service_tier: 'default' },
    model_extra_body: { manual: { temperature: 0.7 } },
  }
  f.setItems([old])
  assert.equal(props.providers[0], old)
  const draft = {
    ...savedProviderDraft(old),
    discoverModels: false,
    extraBodyText: '{"service_tier":"flex"}',
    modelExtraText: '{"manual":{"temperature":0.5}}',
  }
  assert.equal(validateProviderDraft(draft), null)
  const payload = providerPayload(draft, discoveredModels(old))
  assert.deepEqual(payload, {
    id: 'my-api',
    kind: 'responses',
    base_url: 'https://example.invalid/v1',
    models: [],
    api_key_env: '',
    custom_models: ['manual'],
    discover_models: false,
    extra_body: { service_tier: 'flex' },
    model_extra_body: { manual: { temperature: 0.5 } },
  })
  assert.match(await props.onSaveProvider(payload), language === 'zh' ? /已保存/ : /Saved/)
  assert.deepEqual(f.calls[0], ['provider.save', { provider: payload }])
  assert.equal(props.providers[0].provider_id, 'my-api')
  const env = providerPayload(
    { ...draft, keyMode: 'env', keyEnv: 'MY_API_KEY', key: 'discarded-secret' },
    [],
  )
  assert.equal(env.api_key_env, 'MY_API_KEY')
  assert.equal('api_key' in env, false)
  const direct = providerPayload(
    { ...draft, keyMode: 'direct', keyEnv: 'IGNORED', key: 'dummy-secret' },
    [],
  )
  assert.equal(direct.api_key_env, '')
  assert.equal(direct.api_key, 'dummy-secret')
  await props.onSaveProvider(env)
  await props.onSaveProvider(direct)
  assert.deepEqual(f.calls.slice(1), [
    ['provider.save', { provider: env }],
    ['provider.save', { provider: direct }],
  ])
  assert.equal(parseExtraBody('{"model":"override"}').ok, false)
  assert.equal(parseModelExtraBody('{"manual":{"messages":[]}}').ok, false)
  assert.notEqual(validateProviderDraft({ ...draft, customModels: [] }), null)
  assert.notEqual(validateProviderDraft({ ...draft, url: 'file:///foo' }), null)
})

test('provider deletion is two-step and all account actions preserve original RPC arguments', async () => {
  const f = fixture()
  const props = createProviderProps(f.controller)
  await props.onRecheck('my-api')
  assert.deepEqual(await props.deleteProvider('my-api', false), f.result)
  const removed = await props.deleteProvider('my-api', true)
  assert.equal(removed.deleted, true)
  const actions = [
    ['chatgpt.status', undefined],
    ['chatgpt.add', { method: 'browser' }],
    ['chatgpt.add', { method: 'device' }],
    ['chatgpt.import', undefined],
    ['chatgpt.switch', { key: 'account-1' }],
    ['chatgpt.delete', { key: 'account-2' }],
    ['chatgpt.set_auto_rotate', { enabled: false }],
    ['chatgpt.set_fast_mode', { mode: 'team_only' }],
    ['agy.status', undefined],
    ['agy.add', { method: 'manual' }],
    ['agy.import', { json: '{"example":"dummy"}' }],
    ['agy.submit_code', { code: 'mock-code' }],
    ['agy.cancel_login', undefined],
    ['agy.switch', { key: 'account-1' }],
    ['agy.delete', { key: 'account-2' }],
    ['agy.set_auto_rotate', { enabled: true }],
  ]
  for (const [method, params] of actions) await props.accountAction(method, params)
  await props.onAccountsChanged()
  assert.equal(await props.loadClaudeChannel(), 'sdk')
  assert.equal(await props.saveClaudeChannel('sdk_harness'), 'sdk_harness')
  assert.deepEqual(f.calls, [
    ['provider.check', { provider_id: 'my-api' }],
    ['provider.delete', { provider_id: 'my-api', force: false }],
    ['provider.delete', { provider_id: 'my-api', force: true }],
    ...actions,
    ['refreshProviders'],
    ['claude.channel.get'],
    ['claude.channel.set', { channel: 'sdk_harness' }],
  ])
})

test('privileged callbacks check the current permissions and redact a rejected direct key', async () => {
  const f = fixture()
  const props = createProviderProps(f.controller)
  const action = props.accountAction
  const remove = props.deleteProvider
  const saveChannel = props.saveClaudeChannel
  f.setAllowed(false)
  assert.equal(props.deleteProvider, undefined)
  assert.equal(props.saveClaudeChannel, undefined)
  await assert.rejects(action('chatgpt.switch', { key: 'opaque' }), /FORBIDDEN/)
  await assert.rejects(remove('my-api', true), /FORBIDDEN/)
  await assert.rejects(saveChannel('sdk_harness'), /FORBIDDEN/)
  await assert.rejects(props.onRecheck('my-api'), /FORBIDDEN/)
  await assert.rejects(props.onSaveProvider({ id: 'my-api' }), /FORBIDDEN/)
  assert.deepEqual(f.calls, [])
  f.setAllowed(true)
  f.setSupported(false)
  assert.equal(props.accountAction, undefined)
  f.setSupported(true)
  f.controller.saveProvider = async () => {
    throw Error('upstream rejected dummy-secret')
  }
  await assert.rejects(
    props.onSaveProvider({ id: 'my-api', api_key: 'dummy-secret' }),
    (error) => error.message.includes('[redacted]') && !error.message.includes('dummy-secret'),
  )
})
