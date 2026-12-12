// The workspace model tune reaches an agent this binding builds.
//
// `MODEL.md` in the workspace root is the workspace's own sampling answer, and
// the root is the host's to name through `workspaceRoot`. Nothing is inferred
// from where the process stands, so an agent built for a repository runs with
// that repository's tune only when the builder says which repository it is, and
// a declared workspace with no file is handed the commented-out template so the
// vocabulary is discoverable and nothing changes.
import test from 'ava'
import { mkdtempSync, writeFileSync, readFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { AgentBuilder } from '../index.js'

const CONFIG = {
  name: 'workspace-tune',
  model: 'openai/gpt-4o',
  baseUrl: 'http://127.0.0.1:9/v1',
  apiKey: 'test',
  systemPrompt: 'test',
  temperature: 0.7,
  timeoutSecs: 5,
  apiMode: 'chat',
}

// `temperature` is an f32 on the Rust side, so a tuned 0.15 arrives as
// 0.15000000596046448 and is compared with a tolerance.
function close(t, actual, expected, message) {
  t.true(Math.abs(actual - expected) < 1e-6, message || `${actual} ~ ${expected}`)
}

function workspace(files) {
  const root = mkdtempSync(join(tmpdir(), 'jsbos-tune-'))
  for (const [name, text] of Object.entries(files)) {
    writeFileSync(join(root, name), text)
  }
  return root
}

test('MODEL.md tunes the sampling of the agent built for that workspace', async (t) => {
  const root = workspace({
    'MODEL.md': '---\ntemperature: 0.15\nmax_tokens: 4096\n---\n',
  })
  const agent = await new AgentBuilder(null, { ...CONFIG, workspaceRoot: root }).start()
  t.teardown(() => agent.close())

  const config = agent.config
  close(t, config.temperature, 0.15, 'the frontmatter temperature wins')
  t.is(config.max_tokens, 4096, 'and the token cap with it')
  t.is(config.model, CONFIG.model, 'a tune never moves the model')
})

test('a workspace with no MODEL.md is given the inert template', async (t) => {
  const root = workspace({})
  const agent = await new AgentBuilder(null, { ...CONFIG, workspaceRoot: root }).start()
  t.teardown(() => agent.close())

  close(t, agent.config.temperature, 0.7, 'the template changes nothing')
  const written = readFileSync(join(root, 'MODEL.md'), 'utf8')
  t.true(written.length > 0, 'the workspace is handed the template')
  for (const line of written.split('\n')) {
    t.true(line.startsWith('#') || line.startsWith('---') || line.trim() === '', 'the template stays inert: ' + line)
  }
})

test('a tune that names a model leaves the config in force', async (t) => {
  const root = workspace({
    'MODEL.md': '---\ntemperature: 0.0\nmodel: other/model\n---\n',
  })
  const agent = await new AgentBuilder(null, { ...CONFIG, workspaceRoot: root }).start()
  t.teardown(() => agent.close())

  const config = agent.config
  t.is(config.model, CONFIG.model, 'a tune never picks a model')
  close(t, config.temperature, 0.7, 'a refused tune is not half-applied')
})

test('a builder that names no workspace reads no MODEL.md', async (t) => {
  workspace({ 'MODEL.md': '---\ntemperature: 0.15\nmax_tokens: 4096\n---\n' })
  const agent = await new AgentBuilder(null, CONFIG).start()
  t.teardown(() => agent.close())

  const config = agent.config
  close(t, config.temperature, 0.7, 'the configured sampling stands as written')
  t.not(config.max_tokens, 4096, 'and no cap arrives from anywhere')
})
