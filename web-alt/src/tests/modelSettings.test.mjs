import assert from 'node:assert/strict'
import { test } from 'node:test'
import { tierThinkingChoices } from '../../../web/src/features/providers/providerStatus.ts'
import { createModelProps } from '../components/settings/modelProviderProps.ts'
import { language } from '../theme/i18n.ts'

const model = (provider, id, effort = 'medium') => ({
  provider_id: provider,
  model_id: id,
  default_thinking: effort,
})
const primary = model('chatgpt', 'gpt-6.3-astra', 'persistent')
const fallback = model('relay', 'gpt-6.2-sol')
const binding = { tier: 'xhigh', primary, fallback }

function fixture() {
  let sid = 's1'
  let canWrite = true
  let tiers = [{ tier: 'xhigh', primary: fallback }]
  const calls = []
  const controller = {
    store: {
      tiers: () => tiers,
      availableModels: () => [fallback],
      activeSessionId: () => sid,
      getRawSession: (id) => ({ workspaceId: id === 's1' ? 'w1' : 'w2' }),
      connection: () => ({
        advertisedMethods: ['tier.set', 'model.set_enabled'],
        unsupportedMethods: {},
      }),
    },
    canCall: (_, scope) => scope !== 'manage' || canWrite,
    listProjectTiers: async (id) => {
      calls.push(['project', id])
      return [binding]
    },
    saveTier: async (params) => {
      calls.push(['tier', params])
    },
    listModels: async () => ({ items: [fallback], provider_windows: {} }),
    setModelEnabled: async (params) => {
      calls.push(['model', params])
    },
    setProviderContextWindow: async (...args) => {
      calls.push(['provider-window', ...args])
    },
    refreshUsage: async () => {
      calls.push(['usage'])
    },
    refreshProviders: async () => {
      calls.push(['providers'])
    },
    globalContextWindow: () => 256000,
    globalMaxOutputTokens: () => 131072,
    ultraDefaultTiers: () => ({
      main: 'high',
      lead: 'med',
      one_shot: 'low',
      resident: 'med',
      review: 'high',
    }),
    saveFeatures: async (params) => {
      calls.push(['features', params])
    },
    loadCacheKeepalive: async () => ({ enabled: true, providers: {}, models: {} }),
    saveCacheKeepalive: async (cfg) => {
      calls.push(['keepalive', cfg])
      return cfg
    },
  }
  return {
    calls,
    props: createModelProps(controller),
    changeSession: () => {
      sid = 's2'
    },
    replaceTiers: () => {
      tiers = [binding]
    },
    revoke: () => {
      canWrite = false
    },
  }
}

test('stock model draft adapter saves machine/project limits, fallback, Ultra and keepalive through exact RPC facade', async () => {
  const f = fixture()
  const p = f.props
  assert.equal(p.workspaceId, 'w1')
  assert.deepEqual(await p.loadProjectTiers('w1'), [binding])
  f.changeSession()
  assert.equal(p.workspaceId, 'w2')
  assert.equal(p.tiers[0].primary, fallback)
  f.replaceTiers()
  assert.deepEqual(p.tiers, [binding])
  await p.onSaveTier('machine', binding)
  await p.onSaveTier('project', { ...binding, fallback: null }, 'w2')
  await assert.rejects(p.onSaveTier('project', binding), language === 'zh' ? /项目/ : /project/)
  await p.setModelEnabled('relay', 'gpt-6.2-sol', false)
  await p.setProviderContextWindow('relay', 32000)
  await p.setModelContextWindow('relay', 'gpt-6.2-sol', 128000)
  await p.setModelMaxOutput('relay', 'gpt-6.2-sol', null)
  await p.onSaveGlobalContextWindow(null)
  await p.setGlobalMaxOutput(16000)
  const ultra = { ...p.ultraDefaultTiers, main: 'xhigh' }
  await p.onSaveUltraDefaultTiers(ultra)
  const ka = { ...(await p.loadCacheKeepalive()), providers: { relay: 300 } }
  assert.deepEqual(await p.saveCacheKeepalive(ka), ka)
  assert.deepEqual(f.calls, [
    ['project', 'w1'],
    ['tier', { scope: 'machine', tier: 'xhigh', primary, fallback }],
    ['tier', { scope: 'project', id: 'w2', tier: 'xhigh', primary, fallback: null }],
    ['model', { provider_id: 'relay', model_id: 'gpt-6.2-sol', enabled: false }],
    ['provider-window', 'relay', 32000],
    [
      'model',
      { provider_id: 'relay', model_id: 'gpt-6.2-sol', override: { context_window: 128000 } },
    ],
    ['usage'],
    [
      'model',
      { provider_id: 'relay', model_id: 'gpt-6.2-sol', override: { max_output_tokens: null } },
    ],
    ['features', { scope: 'machine', global_context_window: null }],
    ['usage'],
    ['features', { scope: 'machine', default_max_output_tokens: 16000 }],
    ['providers'],
    ['features', { scope: 'machine', ultra_default_tiers: ultra }],
    ['keepalive', ka],
  ])
})

test('adapter gates write controls while retaining read access; stock tier selector requires current backend marker', async () => {
  const f = fixture()
  f.revoke()
  assert.equal(f.props.unsupportedMethods['tier.set'], true)
  assert.equal(f.props.setModelEnabled, undefined)
  assert.equal(f.props.setProviderContextWindow, undefined)
  assert.equal(f.props.setModelContextWindow, undefined)
  assert.equal(f.props.setModelMaxOutput, undefined)
  assert.equal(f.props.saveCacheKeepalive, undefined)
  assert.equal(f.props.onSaveUltraDefaultTiers, undefined)
  assert.deepEqual(await f.props.loadProjectTiers('w1'), [binding])
  await assert.rejects(f.props.onSaveTier('machine', binding), /permission/)
  const id = 'gpt-6.3-astra'
  const status = {
    provider_id: 'chatgpt',
    kind: 'chatgpt',
    available: true,
    models: [id],
    thinking_capabilities: { [id]: { effort_levels: ['medium', 'max'], native_persistent: true } },
  }
  assert.ok(!tierThinkingChoices(status, id).includes('persistent'))
  status.thinking_capabilities[id].native_persistent_tier = true
  assert.ok(tierThinkingChoices(status, id).includes('persistent'))
})
