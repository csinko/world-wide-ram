'use strict';

process.env.ORBIT_TEST_MODE = '1';

const test = require('node:test');
const assert = require('node:assert/strict');
const { handleBudgetPayload } = require('./index.js');

const quietLog = { info() {}, warn() {}, error() {} };

test('does NOT trip on heads-up spend below $1000', async () => {
  let called = false;
  const res = await handleBudgetPayload(
    {
      budgetDisplayName: 'orbit-killswitch-1000',
      costAmount: 750.5,
      budgetAmount: 1000,
      alertThresholdExceeded: 0.75,
      currencyCode: 'USD',
    },
    {
      killThresholdUsd: 1000,
      getAccessToken: async () => {
        called = true;
        return 'tok';
      },
      log: quietLog,
    }
  );
  assert.equal(res.tripped, false);
  assert.equal(res.reason, 'below_threshold');
  assert.equal(called, false);
});

test('does NOT trip on forecast-only alert when actual spend is below $1000', async () => {
  let called = false;
  const res = await handleBudgetPayload(
    {
      budgetDisplayName: 'orbit-killswitch-1000',
      costAmount: 120.0,
      budgetAmount: 1000,
      forecastThresholdExceeded: 1.0,
      currencyCode: 'USD',
    },
    {
      killThresholdUsd: 1000,
      getAccessToken: async () => {
        called = true;
        return 'tok';
      },
      log: quietLog,
    }
  );
  assert.equal(res.tripped, false);
  assert.equal(called, false);
});

test('trips at >= $1000 actual spend: stops all RUNNING VMs and strips allUsers from GCS', async () => {
  const calls = [];
  const fakeFetch = async (url, init = {}) => {
    calls.push({ url, method: init.method || 'GET', body: init.body });
    if (url.includes('/aggregated/instances')) {
      return {
        ok: true,
        json: async () => ({
          items: {
            'zones/us-central1-a': {
              instances: [
                { name: 'orbit-mission-control', zone: '.../zones/us-central1-a', status: 'RUNNING' },
                { name: 'already-stopped', zone: '.../zones/us-central1-a', status: 'TERMINATED' },
              ],
            },
            'zones/europe-west3-a': {
              instances: [
                { name: 'orbit-frankfurt', zone: '.../zones/europe-west3-a', status: 'RUNNING' },
              ],
            },
          },
        }),
      };
    }
    if (url.endsWith('/stop')) {
      return { ok: true, text: async () => '{}' };
    }
    if (url.endsWith('/iam') && (!init.method || init.method === 'GET')) {
      return {
        ok: true,
        json: async () => ({
          etag: 'abc',
          bindings: [
            { role: 'roles/storage.objectViewer', members: ['allUsers'] },
            { role: 'roles/storage.objectAdmin', members: ['user:csinko@gmail.com'] },
          ],
        }),
      };
    }
    if (url.endsWith('/iam') && init.method === 'PUT') {
      return { ok: true, text: async () => '{}' };
    }
    throw new Error(`unexpected URL: ${url}`);
  };

  const res = await handleBudgetPayload(
    {
      budgetDisplayName: 'orbit-killswitch-1000',
      costAmount: 1000.01,
      budgetAmount: 1000,
      alertThresholdExceeded: 1.0,
      currencyCode: 'USD',
    },
    {
      killThresholdUsd: 1000,
      projectId: 'world-wide-ram',
      nixCacheBucket: 'world-wide-ram-nix-cache',
      fetchImpl: fakeFetch,
      getAccessToken: async () => 'fake-token',
      log: quietLog,
    }
  );

  assert.equal(res.tripped, true);
  assert.deepEqual(res.stoppedVms, [
    'us-central1-a/orbit-mission-control',
    'europe-west3-a/orbit-frankfurt',
  ]);
  assert.equal(res.lockedBucket, true);

  const iamPut = calls.find((c) => c.method === 'PUT' && c.url.endsWith('/iam'));
  assert.ok(iamPut);
  const newPolicy = JSON.parse(iamPut.body);
  assert.equal(newPolicy.bindings.length, 1);
  assert.equal(newPolicy.bindings[0].role, 'roles/storage.objectAdmin');
});

test('ignores malformed payloads safely', async () => {
  const res1 = await handleBudgetPayload(null, { log: quietLog });
  assert.equal(res1.tripped, false);
  const res2 = await handleBudgetPayload({ costAmount: 'not-a-number' }, { log: quietLog });
  assert.equal(res2.tripped, false);
});
