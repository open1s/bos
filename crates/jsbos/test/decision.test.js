// Decision Intelligence runtime binding tests.
import test from 'ava'
import { DecisionRuntime } from '../index.js'

function toolRequest() {
  return {
    request_id: 'req-js-1',
    contract: { id: 'tool.ranking', version: '1.0.0' },
    decision_type: 'choice',
    input: { task: 'pick one' },
    candidates: [
      { id: 'a', description: 'first' },
      { id: 'b', description: 'second' },
    ],
  }
}

test('disabled decision runtime does no provider work', (t) => {
  const runtime = new DecisionRuntime()
  t.false(runtime.enabled)
  t.deepEqual(runtime.contracts(), [])
  t.deepEqual(runtime.journal(), [])

  const disabled = DecisionRuntime.fromConfig({
    enabled: false,
    provider: { kind: 'unknown' },
  })
  t.false(disabled.enabled)
})

test('deterministic decision runtime decides and journals', async (t) => {
  const runtime = new DecisionRuntime({
    enabled: true,
    mode: 'shadow',
    provider: { kind: 'deterministic', preference: ['b', 'a'] },
    enabled_contracts: ['tool.ranking'],
  })
  t.true(runtime.enabled)
  t.true(runtime.contracts().some((c) => c.id === 'tool.ranking'))

  const run = await runtime.decide(toolRequest())
  t.is(run.outcome, 'recommended')
  t.is(run.disposition, 'shadow_only')
  t.is(run.recommendation.candidate_id, 'b')
  t.deepEqual(run.recommendation.ranked, ['b', 'a'])

  const flagged = await runtime.decide(toolRequest(), 'flagged')
  t.is(flagged.disposition, 'auto_adopted')

  const records = runtime.journal()
  t.true(records.length >= 1)
  t.is(records[0].contract.id, 'tool.ranking')
  t.is(runtime.journal({ contract_id: 'tool.ranking', limit: 1 }).length, 1)
})

test('invalid config and request are rejected', async (t) => {
  t.throws(() => new DecisionRuntime({ enabled: true, provider: { kind: 'missing' } }))
  const runtime = new DecisionRuntime({ enabled: true, provider: { kind: 'deterministic' } })
  await t.throwsAsync(() => runtime.decide({ not: 'a request' }))
  const disabled = new DecisionRuntime()
  await t.throwsAsync(() => disabled.decide(toolRequest()))
})
