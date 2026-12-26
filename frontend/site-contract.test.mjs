import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { getSiteDefinition } from './src/lib/hivemind-site-data.mjs';
import { EXAMPLES } from './src/lib/docs/examples.mjs';
import { DOCS_GROUP_IDS, DOCS_PAGE_SLUGS } from './src/lib/docs/structure.mjs';

test('frontend lockfiles retain the complete bundled WASM dependency graph', () => {
  for (const surface of ['.', 'master-ui', 'worker-ui']) {
    const lock = JSON.parse(fs.readFileSync(new URL(`./${surface}/package-lock.json`, import.meta.url), 'utf8'));
    const wasmPath = 'node_modules/@tailwindcss/oxide-wasm32-wasi';
    const wasm = lock.packages[wasmPath];
    assert.ok(wasm, `${surface} must lock the optional Tailwind WASM package`);
    for (const dependency of Object.keys(wasm.dependencies)) {
      const entry = lock.packages[`${wasmPath}/node_modules/${dependency}`]
        ?? lock.packages[`node_modules/${dependency}`];
      assert.ok(entry?.version, `${surface} must lock the WASM dependency ${dependency} for clean npm installs`);
      if (!entry.inBundle) {
        assert.ok(entry.resolved && entry.integrity, `${surface} ${dependency} must have verified package metadata`);
      }
    }
  }
});

test('site definition exposes only official website and account-center routes', () => {
  const site = getSiteDefinition('en');
  const zhSite = getSiteDefinition('zh');
  const publicCopy = [
    site.brand.strap,
    site.hero.badge,
    site.hero.title,
    site.hero.body,
    ...site.hero.bullets,
    ...site.sections.stats.flatMap((item) => [item.value, item.label]),
    ...site.sections.features.flatMap((item) => [item.title, item.body]),
    ...site.sections.workflow.flatMap((item) => [item.title, item.body]),
    ...zhSite.hero.bullets,
    zhSite.brand.strap,
    zhSite.hero.badge,
    zhSite.hero.title,
    zhSite.hero.body,
    ...zhSite.sections.stats.flatMap((item) => [item.value, item.label]),
    ...zhSite.sections.features.flatMap((item) => [item.title, item.body]),
    ...zhSite.sections.workflow.flatMap((item) => [item.title, item.body]),
  ].join('\n');

  assert.equal(site.brand.name, 'Hivemind');
  assert.deepEqual(
    site.routes.map((route) => route.id),
    [
      'home',
      'login',
      'register',
      'account',
      'forgot-password',
      'forgot-username',
      'verify-email',
      'reset-password',
      'pricing',
      'share',
      'download',
      'security',
      'faq',
      'docs',
      'terms',
      'terms-of-service',
      'privacy',
    ]
  );
  // The point of pinning the route list: the official site is a product and
  // account surface, so an operations console must never appear in it.
  for (const forbidden of ['dashboard', 'tasks', 'workers', 'nodes']) {
    assert.ok(
      !site.routes.some((route) => route.id === forbidden),
      `official site must not expose a ${forbidden} route`
    );
  }
  assert.match(site.hero.title, /task|network|account/i);
  assert.ok(zhSite.hero.title.length > 8);
  assert.ok(zhSite.hero.body.length > 20);
  assert.doesNotMatch(publicCopy, /repository|repo|runtime|endpoint|JWT|gRPC|nodepool|master API|contract/i);
  assert.doesNotMatch(publicCopy, /\/api\/tasks|\/api\/workers|register-worker/i);
  assert.doesNotMatch(publicCopy, /嚙罵?徑?悴?院???/);
  assert.ok(site.sections.features.length >= 4);
});

test('public copy explains cross-account worker scheduling and prices every function form', () => {
  for (const locale of ['en', 'zh']) {
    const site = getSiteDefinition(locale);
    const featureCopy = site.sections.features.map((feature) => `${feature.title}\n${feature.body}`).join('\n');
    const quickstartCopy = site.sections.docs.quickstart
      .map((item) => `${item.title}\n${item.body}`)
      .join('\n');
    const termsCopy = site.sections.terms.groups
      .flatMap((group) => [group.title, ...group.items])
      .join('\n');
    const publicCopy = `${featureCopy}\n${quickstartCopy}\n${termsCopy}`;

    if (locale === 'en') {
      assert.match(publicCopy, /another (Hivemind )?user/i);
      assert.match(publicCopy, /not (a )?guaranteed destination|not necessarily your own/i);
    } else {
      assert.match(publicCopy, /其他.*(使用者|用戶)/);
      assert.match(publicCopy, /不保證.*(自己|自有).*(電腦|機器)/i);
    }

    const rows = site.sections.docs.billing.functionRows;
    assert.ok(rows, `${locale} billing must publish function-level pricing`);
    assert.deepEqual(
      rows.map((row) => row.id),
      ['len', 'get', 'contains', 'user-function', 'print'],
      `${locale} billing must cover every supported function form`
    );
    for (const row of rows) {
      assert.match(row.price, /6 CPT|6 usage units|6 個 usage unit|6 點|6 單位/i, `${locale} ${row.id} needs its call price`);
      assert.ok(row.note.length > 20, `${locale} ${row.id} needs a pricing explanation`);
    }
  }
});

test('documentation page renders the function-level pricing table', () => {
  const docsSource = fs.readFileSync(
    new URL('./src/components/pages/docs-reference.tsx', import.meta.url),
    'utf8'
  );

  assert.match(docsSource, /docs\.billing\.functionRows\.map/);
  assert.match(docsSource, /Function-level pricing/);
  assert.match(docsSource, /函式級計價/);
  assert.match(docsSource, /row\.price/);
  assert.match(docsSource, /row\.note/);
  assert.match(docsSource, /docs\.billing\.examples\.map/);
  assert.match(docsSource, /docs\.billing\.platforms\.map/);
});

test('billing docs publish receipt-backed examples and a platform support matrix', () => {
  for (const locale of ['en', 'zh']) {
    const docs = getSiteDefinition(locale).sections.docs;
    const examples = docs.billing.examples;

    assert.ok(examples.length >= 3, `${locale} billing needs worked receipt examples`);
    assert.match(docs.billing.body, /replica|副本/i);
    assert.match(docs.billing.formula, /replica_budget|確定性/);
    assert.match(docs.billing.formula, /max_cpt/);
    assert.match(docs.billing.formula, /charged_cpt.*max_cpt/);
    assert.match(docs.billing.formula, /10%/);
    assert.match(docs.billing.formula, /refund_cpt|退回/);
    const billingNotes = docs.billing.notes.join(' ');
    assert.match(billingNotes, locale === 'en' ? /whole-task maximum charge/ : /整份任務的最高總收費/);
    assert.match(billingNotes, locale === 'en' ? /Automatic paid retries are disabled/ : /自動付費重試會停用/);
    assert.match(billingNotes, locale === 'en' ? /not retroactively recalculated or refunded/ : /不會追溯重算或退款/);

    for (const example of examples) {
      assert.ok(example.program.length > 10, `${locale} ${example.id} needs the program`);
      assert.ok(example.receiptUsageUnits > 0, `${locale} ${example.id} needs receipt usage`);
      assert.equal(
        Object.hasOwn(example, 'totalCpt'),
        false,
        `${locale} ${example.id} must not publish a fixed whole-task total`
      );
      assert.match(
        example.breakdown,
        /replica|副本|valid|有效/i,
        `${locale} ${example.id} must identify replica/evidence billing semantics`
      );
      assert.ok(example.breakdown.length > 20, `${locale} ${example.id} needs a billing breakdown`);
    }

    assert.deepEqual(
      docs.billing.platforms.map((platform) => platform.id),
      ['linux', 'macos', 'wsl', 'windows-native'],
      `${locale} docs must publish all supported host paths`
    );
    const windows = docs.billing.platforms.find((platform) => platform.id === 'windows-native');
    assert.equal(windows.status, locale === 'en' ? 'Supported' : '支援');
    assert.match(windows.check, /Windows|工作|task|charge|扣款/i);

  }
});

test('task observability is exposed by the trusted API and rendered by Master UI', () => {
  const proto = fs.readFileSync(new URL('../proto/hivemind.proto', import.meta.url), 'utf8');
  const nodeManager = fs.readFileSync(
    new URL('../hivemind-rs/crates/node-manager/src/grpc.rs', import.meta.url),
    'utf8'
  );
  const masterApi = fs.readFileSync(
    new URL('../hivemind-rs/crates/master-api/src/handlers.rs', import.meta.url),
    'utf8'
  );
  const masterUi = fs.readFileSync(new URL('./master-ui/src/App.jsx', import.meta.url), 'utf8');
  const observability = fs.readFileSync(new URL('./master-ui/src/taskObservability.mjs', import.meta.url), 'utf8');
  const fields = {
    worker_id: 'workerId',
    provider_user: 'providerUser',
    dispatch_status: 'dispatchStatus',
    usage_units: 'usageUnits',
    max_cpt: 'chargeCapCpt',
  };

  for (const [field, property] of Object.entries(fields)) {
    assert.match(proto, new RegExp(`\\b${field}\\b`), `proto must expose ${field}`);
    assert.match(nodeManager, new RegExp(`\\b${field}\\b`), `nodepool must populate ${field}`);
    assert.match(masterApi, new RegExp(`\\b${field}\\b`), `Master API must forward ${field}`);
    assert.match(observability, new RegExp(`\\b${field}\\b`), `Master normalizer must consume ${field}`);
    assert.match(masterUi, new RegExp(`observability\\.${property}\\b`), `Master UI must render ${field}`);
  }
  assert.match(masterUi, /normalizeTaskObservability\(task\)/);
  assert.match(masterUi, /Credits used|Charged|Billed|結算/);
  assert.match(masterUi, /Shared by/);
  assert.match(masterUi, /Progress/);
});

// Documentation drifts away from the system silently: nothing breaks when a
// published limit stops matching the one that is actually enforced. Read the
// real constants and compare, so the docs page cannot quietly become fiction.
function evaluateRustLiteral(raw, name) {
  const value = raw
    .replace(/_/g, '')
    .split('*')
    .map((part) => Number(part.trim()))
    .reduce((product, part) => product * part, 1);
  assert.ok(Number.isFinite(value) && value > 0, `could not evaluate ${name}`);
  return value;
}

/** `pub const NAME: usize = 64 * 1024;` */
function readRustConst(source, name) {
  const match = source.match(new RegExp(`${name}\\s*:\\s*[a-z0-9]+\\s*=\\s*([0-9_ *]+?)\\s*;`));
  assert.ok(match, `could not read const ${name} from the Rust source`);
  return evaluateRustLiteral(match[1], name);
}

/** `max_ops: 1_000_000,` inside a struct literal */
function readRustField(block, name) {
  const match = block.match(new RegExp(`\\b${name}\\s*:\\s*([0-9_][0-9_ *]*?)\\s*,`));
  assert.ok(match, `could not read field ${name} from the Rust source`);
  return evaluateRustLiteral(match[1], name);
}

test('published limits mirror the constants the system actually enforces', () => {
  const proto = fs.readFileSync(
    new URL('../hivemind-rs/crates/proto/src/lib.rs', import.meta.url),
    'utf8'
  );
  const runtime = fs.readFileSync(
    new URL('../executor-rs/crates/managed-function-runtime/src/lib.rs', import.meta.url),
    'utf8'
  );

  const defaults = runtime.match(/impl Default for ExecutionLimits \{[\s\S]*?\n\}/);
  assert.ok(defaults, 'could not locate ExecutionLimits::default()');
  const defaultBlock = defaults[0];

  // Checked per row, not against the whole list: two limits that happen to
  // share a number would otherwise hide each other's drift.
  const expected = {
    taskId: readRustConst(proto, 'TASK_ID_MAX_BYTES'),
    taskSource: readRustConst(proto, 'MANAGED_TASK_SOURCE_MAX_BYTES'),
    jsonInput: readRustConst(proto, 'MANAGED_JSON_INPUT_MAX_BYTES'),
    callDepth: readRustField(defaultBlock, 'max_call_depth'),
    output: readRustField(defaultBlock, 'max_output_bytes'),
    valueBytes: readRustField(defaultBlock, 'max_value_bytes'),
    items: readRustField(defaultBlock, 'max_collection_items'),
    valueDepth: readRustField(defaultBlock, 'max_value_depth'),
    materialization: readRustField(defaultBlock, 'max_value_materialization_bytes'),
  };

  for (const locale of ['en', 'zh']) {
    const limits = getSiteDefinition(locale).sections.docs.limits;
    for (const [id, value] of Object.entries(expected)) {
      const row = limits.find((limit) => limit.id === id);
      assert.ok(row, `${locale} docs must publish a limit row for '${id}'`);
      assert.ok(
        row.value.includes(value.toLocaleString('en-US')),
        `${locale} docs publish '${id}' as "${row.value}", but the system enforces ${value.toLocaleString('en-US')}`
      );
    }
  }
});

test('published failure codes are codes the runtime can actually return', () => {
  const runtime = fs.readFileSync(
    new URL('../executor-rs/crates/managed-function-runtime/src/lib.rs', import.meta.url),
    'utf8'
  );
  const realCodes = new Set(
    [...runtime.matchAll(/RuntimeError::new\(\s*"([a-z_]+)"/g)].map((match) => match[1])
  );
  assert.ok(realCodes.size > 5, 'expected to find the runtime failure codes');

  for (const locale of ['en', 'zh']) {
    for (const failure of getSiteDefinition(locale).sections.docs.failures) {
      assert.ok(
        realCodes.has(failure.code),
        `${locale} docs publish failure code '${failure.code}' that the runtime never returns`
      );
    }
  }
});

test('usage rules state the CPT limitation the product documentation records', () => {
  const limitations = fs.readFileSync(
    new URL('../docs/PUBLIC_NETWORK_LIMITATIONS.md', import.meta.url),
    'utf8'
  );
  assert.match(limitations, /CPT as an internal quota\/budget unit only/i);

  const en = getSiteDefinition('en').sections.terms;
  const zh = getSiteDefinition('zh').sections.terms;
  const enText = [en.summary, ...en.groups.flatMap((group) => [group.title, ...group.items])].join('\n');
  const zhText = [zh.summary, ...zh.groups.flatMap((group) => [group.title, ...group.items])].join('\n');

  assert.match(enText, /not money/i);
  assert.match(enText, /no conversion/i);
  assert.match(enText, /no dispute resolution/i);
  assert.match(enText, /service level agreement/i);
  assert.ok(zhText.includes('不是貨幣'));
  assert.ok(zhText.includes('沒有'));

  // The trust page has to keep admitting what the network check does not cover.
  // These are the limits a user would otherwise discover the hard way.
  for (const locale of ['en', 'zh']) {
    const caveats = getSiteDefinition(locale).sections.security.caveats.join('\n');
    assert.match(
      caveats,
      /reported by each owner|由.*回報/,
      `${locale} trust page must disclose that computer capability numbers come from each owner`
    );
    assert.match(
      caveats,
      /Windows/,
      `${locale} trust page must disclose native Windows support`
    );
  }

  // CPT is quota, not money, so the public copy must never sell it as earnings.
  // The marketplace those words imply is not built yet either.
  const publicCopyFor = (locale) => {
    const site = getSiteDefinition(locale);
    return [
      site.brand.strap,
      site.hero.title,
      site.hero.body,
      ...site.hero.bullets,
      ...site.sections.stats.flatMap((item) => [item.value, item.label]),
      ...site.sections.features.flatMap((item) => [item.title, item.body]),
      ...site.sections.workflow.flatMap((item) => [item.title, item.body]),
    ].join('\n');
  };
  assert.doesNotMatch(publicCopyFor('en'), /\b(income|profit|payout|cash|revenue)\b/i);
  for (const word of ['賺', '收入', '獲利', '金錢']) {
    assert.ok(
      !publicCopyFor('zh').includes(word),
      `zh public copy must not present CPT as money via '${word}'`
    );
  }
});

test('browser API adapter stays on same-origin website-backend account endpoints', () => {
  const source = fs.readFileSync(new URL('./src/lib/hivemind-api.ts', import.meta.url), 'utf8');

  assert.match(source, /fetch\(`\$\{apiBase\}\$\{path\}`/);
  assert.doesNotMatch(source, /NEXT_PUBLIC_API_BASE/);
  assert.match(source, /\/api\/register/);
  assert.match(source, /\/api\/login/);
  assert.match(source, /\/api\/balance/);
  assert.doesNotMatch(source, /\/api\/tasks(\/|`|'|"|\b)/);
  assert.doesNotMatch(source, /\/api\/workers(\/|`|'|"|\b)/);
  assert.doesNotMatch(source, /register-worker/);
});

test('website backend only exposes account-center routes through user service', () => {
  const source = fs.readFileSync(new URL('./bff/account-api.mjs', import.meta.url), 'utf8');

  assert.match(source, /UserService/);
  assert.match(source, /RegisterUser/);
  assert.match(source, /Login/);
  assert.match(source, /GetBalance/);
  assert.match(source, /WEBSITE_NODEPOOL_GRPC_ADDR/);
  assert.doesNotMatch(source, /process\.env\.NODEPOOL_GRPC_ADDR/);
  assert.doesNotMatch(source, /MasterNodeService|NodeManagerService/);
  assert.doesNotMatch(source, /\/tasks|\/workers|register-worker/);
  assert.doesNotMatch(source, /UploadTask|QuoteTask|StopTask|GetAllUserTasks|ListWorkers|RegisterWorkerNode/);
});

test('app shell does not wire official website navigation to master or worker operations', () => {
  const pageSource = fs.readFileSync(new URL('./src/app/page.tsx', import.meta.url), 'utf8');
  const storeSource = fs.readFileSync(new URL('./src/store/app-store.ts', import.meta.url), 'utf8');

  assert.doesNotMatch(pageSource, /DashboardPage|TasksPage|WorkersPage/);
  assert.doesNotMatch(pageSource, /"dashboard"|"tasks"|"workers"/);
  assert.doesNotMatch(storeSource, /"dashboard"|"tasks"|"workers"/);
});

test('top-level documentation describes official site as account center, not an operations console', () => {
  const readme = fs.readFileSync(new URL('../README.md', import.meta.url), 'utf8');

  assert.match(readme, /\*\*Official Site\*\* \(`frontend\/`\).*account center/i);
  assert.match(readme, /WEBSITE_NODEPOOL_GRPC_ADDR/);
  assert.match(readme, /Official Site\s+\|\s+8080\s+\|\s+Public product site and account center/i);
  assert.doesNotMatch(readme, /\*\*Official Site\*\* \(`frontend\/`\).*task submission/i);
  assert.doesNotMatch(readme, /Official Site\s+\|\s+8080\s+\|.*nginx/i);
});

test('official-site onboarding validates input, keeps bearer tokens in memory, and exposes logout', () => {
  const storeSource = fs.readFileSync(new URL('./src/store/app-store.ts', import.meta.url), 'utf8');
  const loginSource = fs.readFileSync(new URL('./src/components/pages/login-page.tsx', import.meta.url), 'utf8');
  const registerSource = fs.readFileSync(new URL('./src/components/pages/register-page.tsx', import.meta.url), 'utf8');
  const accountSource = fs.readFileSync(new URL('./src/components/pages/account-page.tsx', import.meta.url), 'utf8');
  const navbarSource = fs.readFileSync(new URL('./src/components/site/navbar.tsx', import.meta.url), 'utf8');

  assert.doesNotMatch(storeSource, /zustand\/middleware|persist\s*\(/);
  assert.match(storeSource, /clearLegacyAuthStorage/);
  assert.match(loginSource, /validateLoginInput/);
  assert.match(loginSource, /htmlFor="login-username"/);
  assert.match(loginSource, /htmlFor="login-password"/);
  assert.match(registerSource, /validateRegistrationInput/);
  assert.match(registerSource, /htmlFor="register-username"/);
  assert.match(registerSource, /htmlFor="register-confirm-password"/);
  assert.match(accountSource, /parseAccountBalance/);
  assert.match(navbarSource, /logout/);
});

test('release browser QA covers account, worker registration, and task lifecycle surfaces', () => {
  const packageJson = JSON.parse(fs.readFileSync(new URL('./package.json', import.meta.url), 'utf8'));
  const configSource = fs.readFileSync(new URL('./playwright.config.mjs', import.meta.url), 'utf8');
  const flowSource = fs.readFileSync(new URL('./e2e/release-flow.spec.mjs', import.meta.url), 'utf8');

  assert.equal(
    packageJson.scripts['test:e2e'],
    'node node_modules/@playwright/test/cli.js test',
  );
  assert.ok(packageJson.devDependencies['@playwright/test']);
  assert.match(configSource, /HIVEMIND_E2E_EVIDENCE_DIR/);
  assert.match(configSource, /msedge|chrome/);
  assert.match(flowSource, /official site/i);
  assert.match(flowSource, /Account Center/);
  assert.match(flowSource, /Worker console/);
  // Master and Worker sign in through the website authorization page, never with a password.
  assert.match(flowSource, /Sign in with browser/);
  assert.match(flowSource, /Sign in with the Hivemind website/);
  assert.match(flowSource, /Authorize \${appName} sign-in/);
  assert.doesNotMatch(flowSource, /Sign in and connect/);
  assert.match(flowSource, /Master console/);
  assert.match(flowSource, /Check and price/);
  assert.match(flowSource, /Send task/);
  assert.match(flowSource, /Log/);
  assert.match(flowSource, /Output in Log/);
  assert.match(flowSource, /Download/);
  assert.match(flowSource, /Cancel/);
  assert.match(flowSource, /getByLabel\('CPU score'\)\.fill\('1201'\)/);
  // The charge-cap field is labelled "Task charge cap (CPT, fee included)" in the Master console.
  assert.match(flowSource, /getByLabel\('Task charge cap \(CPT, fee included\)'\)\.fill\('200'\)/);
  assert.match(flowSource, /getByLabel\('Task charge cap \(CPT, fee included\)'\)\.fill\('100'\)/);
  assert.doesNotMatch(flowSource, /getByLabel\('Task charge cap \(CPT, fee included\)'\)\.fill\('1000000'\)/);
  assert.doesNotMatch(flowSource, /getByLabel\('Max CPT'\)/);
});

// Settlement copy has to match the billing identity the backend applies:
// a task without a quorum certificate is not charged, and replicas do not sign.
test('settlement copy states the no-quorum rule and makes no signing claim', () => {
  const en = getSiteDefinition('en');
  const zh = getSiteDefinition('zh');
  const enSettlement = [...en.sections.docs.billing.notes, en.sections.docs.settlement.body].join('\n');
  const zhSettlement = [...zh.sections.docs.billing.notes, zh.sections.docs.settlement.body].join('\n');

  assert.match(enSettlement, /not charged/);
  assert.match(zhSettlement, /不會扣款/);
  assert.doesNotMatch(enSettlement, /divergent replicas|independently of quorum/i);
  assert.doesNotMatch(zhSettlement, /獨立於共識|結果不同/);

  // "signed 64-bit" (integer type) and "signed in" / "signed-in" (logged in) are not claims about replicas.
  assert.doesNotMatch(JSON.stringify(en), /\b(signs|signed)\b(?! 64-bit| in\b|-in\b)/i, 'English copy must not claim replicas sign results');
  assert.doesNotMatch(JSON.stringify(zh), /簽署|已簽署/, 'Chinese copy must not claim replicas sign results');
});

test('public copy does not describe a task dashboard on this site', () => {
  for (const locale of ['en', 'zh']) {
    const text = JSON.stringify(getSiteDefinition(locale));
    assert.doesNotMatch(text, /dashboard|任務頁面|task page/i, `${locale} copy must point task submission to Master`);
  }
});

test('platform matrix does not present unreleased platforms as supported', () => {
  for (const locale of ['en', 'zh']) {
    const platforms = getSiteDefinition(locale).sections.docs.billing.platforms;
    for (const id of ['linux', 'macos', 'wsl']) {
      const platform = platforms.find((entry) => entry.id === id);
      assert.notEqual(platform.status, locale === 'en' ? 'Supported' : '支援', `${locale} ${id} is not in the first public version`);
    }
  }
});

test('download page takes its links only from the release metadata', () => {
  const metadata = fs.readFileSync(new URL('./src/lib/downloads.mjs', import.meta.url), 'utf8');
  const page = fs.readFileSync(new URL('./src/components/pages/download-page.tsx', import.meta.url), 'utf8');

  assert.doesNotMatch(metadata, /url: '[^']+'/, 'no download address may be published in source');
  assert.match(metadata, /master: \{ version: '', url: '', sha256: '' \}/);
  assert.match(metadata, /worker: \{ version: '', url: '', sha256: '' \}/);
  assert.match(page, /isPublishedDownload\(release\)/);
  assert.doesNotMatch(page, /https?:\/\//, 'the page must not hard-code a download address');
});

test('website backend limits attempts, bounds request bodies, and never returns account service text', () => {
  const route = fs.readFileSync(new URL('./bff/account-api.mjs', import.meta.url), 'utf8');

  assert.match(route, /createRateLimiter/);
  assert.match(route, /readJsonObject\(request, MAX_BODY_BYTES\)/);
  assert.match(route, /rate_limited/);
  assert.match(route, /registration_failed/);
  // A duplicate username or address gets the site's own code. The account service's text is matched, never returned.
  assert.match(route, /'username_taken'/);
  assert.match(route, /'email_in_use'/);
  assert.doesNotMatch(route, /(message|status_message):\s*response\.status_message/, 'the account service text must not be returned');
});

test('security headers and a non-root container user are configured', () => {
  const headers = fs.readFileSync(new URL('./public/_headers', import.meta.url), 'utf8');
  const dockerfile = fs.readFileSync(new URL('./bff/Dockerfile', import.meta.url), 'utf8');

  for (const header of ['X-Frame-Options', 'X-Content-Type-Options', 'Referrer-Policy', 'Content-Security-Policy']) {
    assert.match(headers, new RegExp(header), `${header} must be set`);
  }
  assert.match(dockerfile, /^USER node$/m);
});

test('the website backend image copies every local module that the backend imports', () => {
  const dockerfile = fs.readFileSync(new URL('./bff/Dockerfile', import.meta.url), 'utf8');
  const escape = (value) => value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

  for (const name of ['server.mjs', 'account-api.mjs', 'turnstile.mjs', 'worker-authorization.mjs']) {
    const source = fs.readFileSync(new URL(`./bff/${name}`, import.meta.url), 'utf8');
    for (const [, specifier] of source.matchAll(/from '(\.\.?\/[^']+)'/g)) {
      if (specifier.startsWith('../src/lib/')) {
        const lib = specifier.slice('../src/lib/'.length);
        assert.match(
          dockerfile,
          new RegExp(`COPY --from=srclib ${escape(lib)} /app/src/lib/${escape(lib)}`),
          `${name} imports ${lib}, which the image must copy`,
        );
      } else if (specifier.startsWith('./')) {
        const local = specifier.slice(2);
        assert.match(dockerfile, new RegExp(`COPY [^\\n]*\\b${escape(local)}\\b`), `${name} imports ${local}, which the image must copy`);
      }
    }
  }
});

test('static export serves the site and sends account calls to the website backend', () => {
  const config = fs.readFileSync(new URL('./next.config.ts', import.meta.url), 'utf8');
  const proxy = fs.readFileSync(new URL('./functions/api/[[path]].js', import.meta.url), 'utf8');

  assert.match(config, /output: "export"/);
  assert.equal(fs.existsSync(new URL('./src/app/api', import.meta.url)), false, 'the static app must not contain route handlers');
  assert.match(proxy, /API_ORIGIN/);
  assert.match(proxy, /CF-Connecting-IP/);
  assert.match(proxy, /PROXY_SHARED_SECRET/);
  assert.doesNotMatch(proxy, /grpc|nodepool/i, 'the Pages function must not talk to the user service directly');
});

test('website backend refuses to start without the proxy secret and checks it before reading bodies', () => {
  const server = fs.readFileSync(new URL('./bff/server.mjs', import.meta.url), 'utf8');

  assert.match(server, /PROXY_SHARED_SECRET/);
  assert.match(server, /process\.exit\(1\)/);
  assert.match(server, /timingSafeEqual/);
  // Match the call sites, not the function definitions, which appear earlier in the file.
  const gate = server.indexOf('if (!fromPagesFunction(req.headers))');
  const bodyRead = server.indexOf('await readBody(req)');
  assert.ok(gate > 0 && bodyRead > gate, 'the secret check must run before the body is read');
});

test('every page in the route list has a renderer, and every navigation target is a page', () => {
  const pageSource = fs.readFileSync(new URL('./src/app/page.tsx', import.meta.url), 'utf8');

  for (const locale of ['en', 'zh']) {
    const site = getSiteDefinition(locale);
    const ids = site.routes.map((route) => route.id);
    for (const id of ids) {
      assert.match(pageSource, new RegExp(`case "${id}":`), `page.tsx must render "${id}"`);
    }
    const targets = [...site.nav, ...site.footer.flatMap((column) => column.links)].map((item) => item.route);
    assert.ok(targets.length > 0, `${locale} navigation must link to pages`);
    for (const target of targets) {
      assert.ok(ids.includes(target), `${locale} navigation target "${target}" must be a page in the route list`);
    }
  }
});

// The documentation pages are built from block data. Every block type and every
// reference section needs a renderer, and both locales must share one structure.
test('documentation pages follow the shared structure in both locales', () => {
  const blocks = fs.readFileSync(new URL('./src/components/pages/docs-blocks.tsx', import.meta.url), 'utf8');
  const reference = fs.readFileSync(new URL('./src/components/pages/docs-reference.tsx', import.meta.url), 'utf8');
  const blockTypes = ['p', 'h2', 'list', 'steps', 'code', 'tabs', 'example', 'table', 'callout', 'links', 'reference'];
  const referenceNames = ['flow', 'terms', 'quickstart', 'settings', 'language', 'billing', 'limits', 'failures', 'api', 'platforms'];
  const exampleIds = new Set(EXAMPLES.map((example) => example.id));

  for (const type of blockTypes) {
    assert.match(blocks, new RegExp(`case "${type}":`), `documentation blocks must render "${type}"`);
  }
  for (const name of referenceNames) {
    assert.match(reference, new RegExp(`case "${name}":`), `reference sections must render "${name}"`);
  }

  // Compares structure only: block kinds, ids, references, and item counts.
  // The wording differs by language on purpose.
  const shape = (page) => ({
    slug: page.slug,
    group: page.group,
    blocks: page.blocks.map((block) => {
      switch (block.type) {
        case 'h2':
          return ['h2', block.id];
        case 'example':
          return ['example', block.id];
        case 'reference':
          return ['reference', block.name];
        case 'links':
          return ['links', block.slugs.join(',')];
        case 'tabs':
          return ['tabs', block.tabs.map((tab) => tab.label).join(',')];
        case 'table':
          return ['table', block.head.length, block.rows.length];
        case 'list':
        case 'steps':
          return [block.type, block.items.length];
        case 'code':
          return ['code', block.lang];
        case 'callout':
          return ['callout', block.tone];
        default:
          return [block.type];
      }
    }),
  });
  const en = getSiteDefinition('en').sections.docs;
  const zh = getSiteDefinition('zh').sections.docs;
  assert.deepEqual(en.groups.map((group) => group.id), DOCS_GROUP_IDS);
  assert.deepEqual(zh.groups.map((group) => group.id), DOCS_GROUP_IDS);
  assert.deepEqual(en.pages.map((page) => page.slug), DOCS_PAGE_SLUGS);
  assert.deepEqual(zh.pages.map((page) => page.slug), DOCS_PAGE_SLUGS);
  assert.deepEqual(
    zh.pages.map(shape),
    en.pages.map(shape),
    'the Chinese pages must mirror the English blocks, ids, examples, and links'
  );

  const published = new Set();
  for (const locale of ['en', 'zh']) {
    for (const page of getSiteDefinition(locale).sections.docs.pages) {
      const headings = page.blocks.filter((block) => block.type === 'h2').map((block) => block.id);
      assert.equal(new Set(headings).size, headings.length, `${locale} ${page.slug} must not repeat a section id`);
      for (const block of page.blocks) {
        assert.ok(blockTypes.includes(block.type), `${locale} ${page.slug} uses unknown block "${block.type}"`);
        if (block.type === 'example') {
          assert.ok(exampleIds.has(block.id), `${locale} ${page.slug} references unknown example "${block.id}"`);
          published.add(block.id);
        }
        if (block.type === 'reference') {
          assert.ok(referenceNames.includes(block.name), `${locale} ${page.slug} references unknown section "${block.name}"`);
        }
        if (block.type === 'links') {
          for (const slug of block.slugs) {
            assert.ok(DOCS_PAGE_SLUGS.includes(slug), `${locale} ${page.slug} links to unknown page "${slug}"`);
          }
        }
      }
    }
  }
  for (const id of exampleIds) {
    assert.ok(published.has(id), `example "${id}" must appear on a documentation page`);
  }
});

// Email verification, password reset, and the account forms are the account-center surface.
// Each piece is checked where it is defined, so a route cannot be added to one place only.
test('every account route is registered in the store, the page switch, and the command palette', () => {
  const accountRoutes = ['forgot-password', 'forgot-username', 'verify-email', 'reset-password'];
  const storeSource = fs.readFileSync(new URL('./src/store/app-store.ts', import.meta.url), 'utf8');
  const pageSource = fs.readFileSync(new URL('./src/app/page.tsx', import.meta.url), 'utf8');
  const paletteSource = fs.readFileSync(new URL('./src/components/site/command-palette.tsx', import.meta.url), 'utf8');

  for (const id of accountRoutes) {
    assert.match(storeSource, new RegExp(`\\| "${id}"`), `the Route union must include "${id}"`);
    assert.match(pageSource, new RegExp(`case "${id}":`), `page.tsx must render "${id}"`);
    assert.match(paletteSource, new RegExp(`"${id}":\\s*\\w+`), `the command palette needs an icon for "${id}"`);
  }
});

test('the browser calls only account paths that the website backend serves', async () => {
  const { ACCOUNT_API_PATHS } = await import('./bff/account-api.mjs');
  const client = fs.readFileSync(new URL('./src/lib/hivemind-api.ts', import.meta.url), 'utf8');
  const called = new Set([...client.matchAll(/"(\/api\/[a-z-]+)"/g)].map((match) => match[1]));

  assert.ok(called.size >= 11, 'the browser client should call the account API');
  for (const path of called) {
    assert.ok(ACCOUNT_API_PATHS.includes(path), `${path} must be served by the website backend`);
  }
});

test('the website backend verifies Turnstile itself and fails closed without a secret', () => {
  const account = fs.readFileSync(new URL('./bff/account-api.mjs', import.meta.url), 'utf8');
  const verifier = fs.readFileSync(new URL('./bff/turnstile.mjs', import.meta.url), 'utf8');

  assert.match(verifier, /https:\/\/challenges\.cloudflare\.com\/turnstile\/v0\/siteverify/);
  assert.match(account, /TURNSTILE_SECRET_KEY/);
  assert.match(account, /captcha_not_configured/);
  assert.match(account, /captcha_failed/);
  assert.doesNotMatch(account, /NEXT_PUBLIC_/, 'the website backend must not read browser-side settings');
});

test('registration collects an email behind Turnstile and does not claim the welcome grant', () => {
  const registerSource = fs.readFileSync(new URL('./src/components/pages/register-page.tsx', import.meta.url), 'utf8');

  assert.match(registerSource, /htmlFor="register-email"/);
  assert.match(registerSource, /TurnstileWidget/);
  assert.match(registerSource, /Check your email to verify the account/);
  assert.doesNotMatch(registerSource, /1000 CPT/);
});

test('the account page offers verification, transfer, and password change through the account API', () => {
  const formsSource = fs.readFileSync(new URL('./src/components/pages/account-forms.tsx', import.meta.url), 'utf8');
  const pageSource = fs.readFileSync(new URL('./src/components/pages/account-page.tsx', import.meta.url), 'utf8');

  assert.match(pageSource, /EmailVerificationForm/);
  assert.match(pageSource, /TransferForm/);
  assert.match(pageSource, /ChangePasswordForm/);
  assert.match(formsSource, /resendVerification\(/);
  assert.match(formsSource, /transferCpt\(/);
  assert.match(formsSource, /changePassword\(/);
  // One key per transfer, reused on retry, so a repeated request cannot send CPT twice.
  assert.match(formsSource, /newIdempotencyKey\(\)/);
});

test('login needs Turnstile too, and the website backend checks it before the sign-in limits', () => {
  const loginSource = fs.readFileSync(new URL('./src/components/pages/login-page.tsx', import.meta.url), 'utf8');
  assert.match(loginSource, /TurnstileWidget/);
  assert.match(loginSource, /captcha_required/);
  const account = fs.readFileSync(new URL('./bff/account-api.mjs', import.meta.url), 'utf8');
  const postLogin = account.match(/async function postLogin\(request, ctx\) \{[\s\S]*?\n\}/)?.[0] ?? '';
  assert.match(postLogin, /verifyHuman/);
  assert.ok(postLogin.indexOf('verifyHuman') < postLogin.indexOf('login(ctx'));
});

test('the site loads no third-party script other than Turnstile, and no analytics', () => {
  const layoutSource = fs.readFileSync(new URL('./src/app/layout.tsx', import.meta.url), 'utf8');
  const policySource = fs.readFileSync(new URL('./src/lib/turnstile-policy.mjs', import.meta.url), 'utf8');

  assert.doesNotMatch(layoutSource, /<script\b/i);
  assert.match(policySource, /challenges\.cloudflare\.com\/turnstile\/v0\/api\.js/);
});

test('the local API rewrite is gated to the development server and the export stays static', () => {
  const config = fs.readFileSync(new URL('./next.config.ts', import.meta.url), 'utf8');

  assert.match(config, /output: "export"/);
  assert.match(config, /PHASE_DEVELOPMENT_SERVER/);
  assert.match(config, /HIVEMIND_LOCAL_API/);
  assert.match(config, /http:\/\/127\.0\.0\.1:3100/);
});

// The repository templates in templates/hcode are the programs the CLI users
// submit. Their documentation examples must be the same programs.
test('repository templates are the programs the documentation examples publish', () => {
  const templates = {
    'policy-gate': '01_policy_gate',
    'weighted-score': '02_weighted_score',
    'batch-sum': '03_batch_sum',
    'price-quote': '04_price_quote',
    'route-task': '05_route_task',
  };
  for (const [id, base] of Object.entries(templates)) {
    const example = EXAMPLES.find((entry) => entry.id === id);
    assert.ok(example, `${id} must be a documentation example`);
    const source = fs.readFileSync(new URL(`../templates/hcode/${base}.hmf`, import.meta.url), 'utf8');
    const input = JSON.parse(fs.readFileSync(new URL(`../templates/hcode/${base}.input.json`, import.meta.url), 'utf8'));
    assert.equal(source.replace(/\r\n/g, '\n').trim(), example.source.trim(), `${id} must match templates/hcode/${base}.hmf`);
    assert.deepEqual(JSON.parse(example.input), input, `${id} must match templates/hcode/${base}.input.json`);
  }
});

// The programs on the pages are the programs the runtime test runs, with the
// same source, input, value, printed output, and usage units.
test('documentation programs are the programs the runtime test runs', () => {
  const runtimeTest = fs
    .readFileSync(
      new URL('../executor-rs/crates/managed-function-runtime/tests/docs_examples.rs', import.meta.url),
      'utf8'
    )
    .replace(/\r\n/g, '\n');

  for (const example of EXAMPLES) {
    assert.ok(runtimeTest.includes(`"${example.id}"`), `${example.id} must be listed in the runtime test`);
    assert.ok(runtimeTest.includes(example.source), `${example.id} source must match the runtime test`);
    assert.ok(runtimeTest.includes(example.input), `${example.id} input must match the runtime test`);
    assert.ok(runtimeTest.includes(JSON.stringify(example.result)), `${example.id} result must match the runtime test`);
    assert.ok(runtimeTest.includes(JSON.stringify(example.output)), `${example.id} output must match the runtime test`);
    assert.ok(Number.isInteger(example.usage) && example.usage > 0, `${example.id} must publish its usage units`);
  }
});
