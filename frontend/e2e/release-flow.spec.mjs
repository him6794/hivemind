import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect, test } from '@playwright/test';

const frontendDirectory = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const repositoryRoot = path.resolve(frontendDirectory, '..');
const evidenceDirectory = path.resolve(
  process.env.HIVEMIND_E2E_EVIDENCE_DIR
    || path.join(repositoryRoot, 'test_logs', 'frontend-e2e'),
);
const officialSiteUrl = process.env.HIVEMIND_SITE_URL || 'http://127.0.0.1:8080';
const masterUiUrl = process.env.HIVEMIND_MASTER_UI_URL || 'http://127.0.0.1:3000';
const workerUiUrl = process.env.HIVEMIND_WORKER_UI_URL || 'http://127.0.0.1:3001';
const taskSourceCode = 'return "Hello from Hivemind sample task";';
const taskInputJson = 'null';
const runSuffix = Date.now().toString(36);
const username = `qa${runSuffix}`.slice(0, 28);
const password = `HiveQA!${runSuffix}`;
const email = `${username}@example.com`;
const completedTaskId = `qa-complete-${runSuffix}`;
const cancelledTaskId = `qa-cancel-${runSuffix}`;
const evidenceLogPath = path.join(evidenceDirectory, 'release-flow-actions.txt');

function evidencePath(filename) {
  return path.join(evidenceDirectory, filename);
}

// Master and Worker never take a password. The sign-in button opens the website authorization
// page in a popup; the signed-in website session approves it, and the app receives its sign-in.
async function signInThroughWebsite(page, buttonName, appName) {
  const popupPromise = page.waitForEvent('popup');
  await page.getByRole('button', { name: buttonName, exact: true }).click();
  const popup = await popupPromise;
  await popup.waitForLoadState('domcontentloaded');
  await expect(popup.getByRole('heading', {
    level: 1,
    name: `Authorize ${appName} sign-in`,
    exact: true,
  })).toBeVisible({ timeout: 30_000 });
  await popup.getByRole('button', { name: 'Authorize', exact: true }).click();
  recordEvidence(`PASS ${appName} sign-in was approved on the website authorization page.`);
}

function recordEvidence(message) {
  fs.appendFileSync(evidenceLogPath, `${new Date().toISOString()} ${message}\n`, 'utf8');
}

async function useEnglish(page) {
  await page.goto(`${officialSiteUrl}/#/`);
  // The site starts in Chinese, so the toggle is named in either language.
  await page.getByRole('button', { name: /^(Switch language|切換語言)$/ }).click();
  await page.getByRole('menuitemradio', { name: 'English', exact: true }).click();
}

// The verification widget writes its token into the form once the check passes. A form submitted before that is refused.
async function waitForCaptcha(page) {
  await page.waitForFunction(() => (document.querySelector('input[name="cf-turnstile-response"]')?.value ?? '').length > 0, null, { timeout: 30_000 });
}

test.describe.serial('release browser flow across the official site, Worker console, and Master console', () => {
  test.beforeAll(() => {
    fs.mkdirSync(evidenceDirectory, { recursive: true });
    fs.writeFileSync(
      evidenceLogPath,
      `${new Date().toISOString()} release browser QA started for user ${username}\n`,
      'utf8',
    );
  });

  test('official site validates registration, exposes account state, and signs out cleanly', async ({ page }) => {
    await page.addInitScript(() => {
      window.localStorage.setItem(
        'hivemind-site-auth',
        JSON.stringify({ state: { token: 'legacy-bearer-token', user: { username: 'legacy' } } }),
      );
    });
    await useEnglish(page);
    await expect.poll(() => page.evaluate(() => window.localStorage.getItem('hivemind-site-auth'))).toBeNull();
    await page.goto(`${officialSiteUrl}/#/register`);
    await expect(page.getByRole('heading', {
      level: 1,
      name: 'Create your account',
      exact: true,
    })).toBeVisible();

    // Sign-up runs in steps: email, username, password, then a review that sends the account.
    await page.getByLabel('Email', { exact: true }).fill(email);
    await page.getByRole('button', { name: 'Next', exact: true }).click();
    await page.getByLabel('Username', { exact: true }).fill(username);
    await page.getByRole('button', { name: 'Next', exact: true }).click();
    await page.getByLabel('Password', { exact: true }).fill(password);
    await page.getByLabel('Confirm password', { exact: true }).fill(`${password}-mismatch`);
    await page.getByRole('button', { name: 'Next', exact: true }).click();
    await expect(page.getByText('Passwords do not match.', { exact: true })).toBeVisible();
    await page.screenshot({
      path: evidencePath('site-registration-validation.png'),
      fullPage: true,
    });
    recordEvidence('PASS official site displayed controlled mismatched-password validation.');

    await page.getByLabel('Confirm password', { exact: true }).fill(password);
    await page.getByRole('button', { name: 'Next', exact: true }).click();
    await expect(page.getByRole('heading', { level: 1, name: 'Check your details', exact: true })).toBeVisible();
    await waitForCaptcha(page);
    await page.getByRole('button', { name: 'Create account', exact: true }).click();
    // A new account is not signed in. The verification email comes first, and the welcome grant follows verification.
    await expect(page.getByRole('heading', { level: 1, name: 'Check your email to verify the account', exact: true })).toBeVisible();
    await expect(page.getByText(`We sent a verification email to ${email}.`, { exact: true })).toBeVisible();
    recordEvidence('PASS official site asked the new account to verify its email before sign-in.');

    await page.goto(`${officialSiteUrl}/#/login`);
    await page.getByLabel('Username', { exact: true }).fill(username);
    await page.getByLabel('Password', { exact: true }).fill(password);
    await waitForCaptcha(page);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await expect(page).toHaveURL(/#\/account$/);
    await expect(page.getByRole('heading', { level: 1, name: 'Account Center', exact: true })).toBeVisible();
    await expect(page.getByText(username, { exact: true })).toBeVisible();
    await expect(page.getByText('CPT balance', { exact: true })).toBeVisible();
    await expect(page.getByText(/^\d+\.\d{2}$/)).toBeVisible();

    const sensitiveStorageKeys = await page.evaluate(() => (
      Object.keys(window.localStorage).filter((key) => /token|auth|session/i.test(key))
    ));
    expect(sensitiveStorageKeys).toEqual([]);
    await page.screenshot({
      path: evidencePath('site-account.png'),
      fullPage: true,
    });
    recordEvidence('PASS official site signed the new account in, loaded balance, and kept the session token out of localStorage.');

    await page.evaluate(() => {
      window.localStorage.setItem(
        'hivemind-site-auth',
        JSON.stringify({ state: { token: 'legacy-bearer-token' } }),
      );
    });
    // The navigation bar has a sign-out button too, so the one in the page body is named.
    await page.getByRole('main').getByRole('button', { name: 'Sign out', exact: true }).click();
    await expect(page).toHaveURL(/#\/$/);
    await expect.poll(() => page.evaluate(() => window.localStorage.getItem('hivemind-site-auth'))).toBeNull();
    await page.goto(`${officialSiteUrl}/#/login`);
    await page.getByLabel('Username', { exact: true }).fill(username);
    await page.getByLabel('Password', { exact: true }).fill(`${password}-wrong`);
    await waitForCaptcha(page);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await expect(page.getByText('The username or password is incorrect.', { exact: true })).toBeVisible();

    await page.getByLabel('Password', { exact: true }).fill(password);
    await waitForCaptcha(page);
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    await expect(page).toHaveURL(/#\/account$/);
    await expect(page.getByText(username, { exact: true })).toBeVisible();
    recordEvidence('PASS official site rejected bad credentials and accepted the correct login.');
  });

  test('Worker console registers capacity and Master console completes, cancels, inspects, and downloads tasks', async ({ page }) => {
    await page.goto(workerUiUrl);
    await expect(page.getByRole('heading', { name: 'Worker console', level: 1 })).toBeVisible();
    await signInThroughWebsite(page, 'Sign in with browser', 'Worker');
    await expect(page.getByText('This computer is ready to receive tasks.', { exact: true })).toBeVisible({ timeout: 45_000 });
    await page.getByRole('tab', { name: 'Computer' }).click();
    const connectionStatus = page.getByRole('status').filter({
      hasText: 'This computer is connected and ready to receive tasks.',
    });
    await expect(connectionStatus).toBeVisible();
    await expect(connectionStatus.getByText('Ready', { exact: true })).toBeVisible();
    await expect(connectionStatus.getByText('Computer ID', { exact: true })).toBeVisible();
    await page.screenshot({
      path: evidencePath('worker-connected.png'),
      fullPage: true,
    });
    recordEvidence('PASS Worker console signed in, checked local capacity, and connected this computer.');

    await page.goto(masterUiUrl);
    await expect(page.getByRole('heading', { name: 'Master console', level: 1 })).toBeVisible();
    await signInThroughWebsite(page, 'Sign in with the Hivemind website', 'Master');
    await expect(page.getByText('Signed in and ready', { exact: true })).toBeVisible();

    await page.getByRole('tab', { name: 'Submit' }).click();
    await page.getByLabel('Task ID').fill(cancelledTaskId);
    await page.getByLabel('Function source (hcode)').fill(taskSourceCode);
    await page.getByLabel('Input data (JSON)').fill(taskInputJson);
    await page.getByText('Advanced: computer requirements').click();
    await page.getByLabel('CPU score').fill('1201');
    await page.getByLabel('Task charge cap (CPT, fee included)').fill('200');
    // A task is sent only after a dry run has priced this exact task.
    await page.getByRole('button', { name: 'Check and price' }).click();
    await expect(page.getByRole('button', { name: 'Send task', exact: true })).toBeEnabled({ timeout: 45_000 });
    await page.getByRole('button', { name: 'Send task', exact: true }).click();
    await page.getByRole('tab', { name: 'Tasks' }).click();
    const cancelledRow = page.locator('.task-row').filter({ hasText: cancelledTaskId });
    await expect(cancelledRow).toBeVisible();
    await cancelledRow.getByRole('button', { name: 'Cancel', exact: true }).click();
    const cancelDialog = page.getByRole('alertdialog');
    await expect(cancelDialog).toBeVisible();
    await expect(cancelDialog).toContainText(cancelledTaskId);
    await expect(cancelDialog.getByRole('heading', { name: 'Cancel this task?' })).toBeVisible();
    await cancelDialog.getByRole('button', { name: 'Cancel task', exact: true }).click();
    await expect(page.getByText(`Task cancelled: ${cancelledTaskId}`, { exact: true })).toBeVisible();
    await expect(cancelledRow.getByText('CANCELLED', { exact: true })).toBeVisible();
    recordEvidence('PASS Master console submitted and cancelled an unschedulable task.');

    await page.getByRole('tab', { name: 'Submit' }).click();
    await page.getByLabel('Task ID').fill(completedTaskId);
    await page.getByLabel('Function source (hcode)').fill(taskSourceCode);
    await page.getByLabel('Input data (JSON)').fill(taskInputJson);
    await page.getByText('Advanced: computer requirements').click();
    await page.getByLabel('CPU score').fill('0');
    await page.getByLabel('Task charge cap (CPT, fee included)').fill('100');
    await page.getByRole('button', { name: 'Send task' }).click();
    await page.getByRole('tab', { name: 'Tasks' }).click();
    const completedRow = page.locator('.task-row').filter({ hasText: completedTaskId });
    await expect(completedRow).toBeVisible();
    await expect(completedRow.getByText('COMPLETED', { exact: true })).toBeVisible({ timeout: 120_000 });

    await completedRow.getByRole('button', { name: 'Log' }).click();
    await expect(page.locator('pre').filter({ hasText: 'Hello from Hivemind sample task' })).toBeVisible();
    await expect(completedRow.getByText('Output in Log', { exact: true })).toBeVisible();

    const downloadPromise = page.waitForEvent('download');
    await completedRow.getByRole('button', { name: 'Download' }).click();
    const download = await downloadPromise;
    const suggestedFilename = download.suggestedFilename();
    expect(path.basename(suggestedFilename)).toBe(suggestedFilename);
    expect(suggestedFilename).toMatch(/^[A-Za-z0-9][A-Za-z0-9._-]*$/);
    expect(suggestedFilename).toContain(completedTaskId);
    const downloadedArtifactPath = evidencePath('master-downloaded-artifact.txt');
    await download.saveAs(downloadedArtifactPath);
    expect(fs.readFileSync(downloadedArtifactPath, 'utf8')).toContain('Hello from Hivemind sample task');

    await page.screenshot({
      path: evidencePath('master-completed-task.png'),
      fullPage: true,
    });
    recordEvidence(`PASS Master console completed a task, loaded the task log, and downloaded safe artifact '${suggestedFilename}'.`);

    await cancelledRow.getByRole('button', { name: 'Download' }).click();
    await expect(page.getByText('Download failed: Artifact not found', { exact: true })).toBeVisible();
    await page.screenshot({
      path: evidencePath('master-missing-artifact.png'),
      fullPage: true,
    });
    recordEvidence('PASS Master console surfaced a controlled missing-artifact failure without stale content.');
  });
});
