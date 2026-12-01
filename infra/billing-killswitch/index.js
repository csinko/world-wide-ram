'use strict';

/**
 * ORBIT Runaway-Billing Circuit Breaker (Cloud Functions Gen2 / Pub/Sub).
 *
 * Triggered by GCP Cloud Billing Budget notifications on Pub/Sub.
 * ONLY fires when ACTUAL spend (`costAmount`) >= `KILL_THRESHOLD_USD` (default $1000).
 * Forecasted spend or lower heads-up thresholds NEVER trigger a shutdown.
 *
 * When tripped:
 *   1. Stops all RUNNING Compute Engine VMs in the project across all zones.
 *   2. Removes `allUsers` / `allAuthenticatedUsers` from the public Nix cache GCS bucket.
 */

const PROJECT_ID = process.env.GCP_PROJECT_ID || 'world-wide-ram';
const NIX_CACHE_BUCKET = process.env.NIX_CACHE_BUCKET || 'world-wide-ram-nix-cache';
const KILL_THRESHOLD_USD = Number(process.env.KILL_THRESHOLD_USD || '1000');
const DRY_RUN = process.env.DRY_RUN === 'true';

async function getAccessToken(fetchImpl = fetch) {
  const res = await fetchImpl(
    'http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token',
    { headers: { 'Metadata-Flavor': 'Google' } }
  );
  if (!res.ok) {
    throw new Error(`metadata token fetch failed: HTTP ${res.status}`);
  }
  const body = await res.json();
  if (!body.access_token) {
    throw new Error('metadata token response missing access_token');
  }
  return body.access_token;
}

async function stopAllRunningInstances(projectId, token, fetchImpl = fetch, log = console) {
  const listUrl = `https://compute.googleapis.com/compute/v1/projects/${encodeURIComponent(projectId)}/aggregated/instances`;
  const listRes = await fetchImpl(listUrl, {
    headers: { Authorization: `Bearer ${token}` },
  });
  if (!listRes.ok) {
    throw new Error(`compute aggregatedList failed: HTTP ${listRes.status} ${await listRes.text()}`);
  }
  const data = await listRes.json();
  const items = data.items || {};
  const stopped = [];

  for (const [scopeKey, scopeVal] of Object.entries(items)) {
    const instances = (scopeVal && scopeVal.instances) || [];
    for (const inst of instances) {
      if (inst.status !== 'RUNNING') continue;
      const zone = (inst.zone || scopeKey).split('/').pop();
      const name = inst.name;
      if (DRY_RUN) {
        log.warn(`[killswitch DRY_RUN] would stop VM ${name} in ${zone}`);
        stopped.push(`${zone}/${name}`);
        continue;
      }
      const stopUrl = `https://compute.googleapis.com/compute/v1/projects/${encodeURIComponent(projectId)}/zones/${encodeURIComponent(zone)}/instances/${encodeURIComponent(name)}/stop`;
      const stopRes = await fetchImpl(stopUrl, {
        method: 'POST',
        headers: { Authorization: `Bearer ${token}` },
      });
      if (!stopRes.ok) {
        log.error(`[killswitch] failed to stop ${name} (${zone}): HTTP ${stopRes.status} ${await stopRes.text()}`);
      } else {
        log.warn(`[killswitch] STOP issued for VM ${name} in ${zone}`);
        stopped.push(`${zone}/${name}`);
      }
    }
  }
  return stopped;
}

async function lockdownPublicBucket(bucketName, token, fetchImpl = fetch, log = console) {
  if (!bucketName) return false;
  const iamUrl = `https://storage.googleapis.com/storage/v1/b/${encodeURIComponent(bucketName)}/iam`;
  const getRes = await fetchImpl(iamUrl, {
    headers: { Authorization: `Bearer ${token}` },
  });
  if (!getRes.ok) {
    log.error(`[killswitch] failed to read IAM for gs://${bucketName}: HTTP ${getRes.status}`);
    return false;
  }
  const policy = await getRes.json();
  let changed = false;
  const newBindings = [];

  for (const b of policy.bindings || []) {
    const filtered = (b.members || []).filter(
      (m) => m !== 'allUsers' && m !== 'allAuthenticatedUsers'
    );
    if (filtered.length !== (b.members || []).length) {
      changed = true;
    }
    if (filtered.length > 0) {
      newBindings.push({ ...b, members: filtered });
    }
  }

  if (!changed) {
    log.info(`[killswitch] gs://${bucketName} already has no public allUsers bindings`);
    return false;
  }

  if (DRY_RUN) {
    log.warn(`[killswitch DRY_RUN] would strip public IAM bindings from gs://${bucketName}`);
    return true;
  }

  const putRes = await fetchImpl(iamUrl, {
    method: 'PUT',
    headers: {
      Authorization: `Bearer ${token}`,
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({ ...policy, bindings: newBindings }),
  });
  if (!putRes.ok) {
    log.error(`[killswitch] failed to update IAM for gs://${bucketName}: HTTP ${putRes.status} ${await putRes.text()}`);
    return false;
  }
  log.warn(`[killswitch] stripped public allUsers access from gs://${bucketName}`);
  return true;
}

async function handleBudgetPayload(payload, opts = {}) {
  const threshold = opts.killThresholdUsd ?? KILL_THRESHOLD_USD;
  const projectId = opts.projectId ?? PROJECT_ID;
  const bucketName = opts.nixCacheBucket ?? NIX_CACHE_BUCKET;
  const fetchImpl = opts.fetchImpl ?? fetch;
  const tokenProvider = opts.getAccessToken ?? (() => getAccessToken(fetchImpl));
  const log = opts.log ?? console;

  if (!payload || typeof payload !== 'object') {
    log.warn('[killswitch] ignoring empty/non-object budget payload');
    return { tripped: false, reason: 'invalid_payload' };
  }

  const costAmount = Number(payload.costAmount);
  const budgetAmount = Number(payload.budgetAmount);
  const currency = payload.currencyCode || 'USD';
  const name = payload.budgetDisplayName || 'unknown';

  if (!Number.isFinite(costAmount) || costAmount < 0) {
    log.warn(`[killswitch] ignoring payload with invalid costAmount: ${payload.costAmount}`);
    return { tripped: false, reason: 'invalid_cost' };
  }

  if (costAmount < threshold) {
    log.info(
      `[killswitch] budget "${name}" actual=${costAmount} ${currency} (budget=${budgetAmount} ${currency}) < kill threshold=${threshold} USD; no shutdown.`
    );
    return { tripped: false, reason: 'below_threshold', costAmount };
  }

  log.error(
    `[killswitch] TRIPPED! budget "${name}" actual=${costAmount} ${currency} >= kill threshold=${threshold} USD. Executing emergency shutdown for ${projectId}!`
  );

  const token = await tokenProvider();
  const stoppedVms = await stopAllRunningInstances(projectId, token, fetchImpl, log);
  const lockedBucket = await lockdownPublicBucket(bucketName, token, fetchImpl, log);

  return {
    tripped: true,
    costAmount,
    stoppedVms,
    lockedBucket,
  };
}

// Register CloudEvent handler when running in Cloud Functions (skipped during unit tests).
if (!process.env.ORBIT_TEST_MODE) {
  const functions = require('@google-cloud/functions-framework');
  functions.cloudEvent('billingKillswitch', async (cloudEvent) => {
    const rawB64 = cloudEvent?.data?.message?.data;
    if (!rawB64) {
      console.warn('[killswitch] CloudEvent missing message.data');
      return;
    }
    let payload;
    try {
      payload = JSON.parse(Buffer.from(rawB64, 'base64').toString('utf8'));
    } catch (err) {
      console.error('[killswitch] failed to parse Pub/Sub JSON:', err.message);
      return;
    }
    await handleBudgetPayload(payload);
  });
}

module.exports = {
  handleBudgetPayload,
  stopAllRunningInstances,
  lockdownPublicBucket,
};
