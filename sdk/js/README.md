# @hivemind/sdk（JavaScript／TypeScript）

呼叫 Master HTTP API 的客戶端。沒有外部相依套件，需要 Node.js 20 以上（以 24 測試）。附有 TypeScript 型別。

Master 不接受其他網站的請求，所以請在 Node.js 或自己的後端使用，不要放在網頁裡；token 也不應該出現在網頁中。

## 安裝

```bash
npm install ./sdk/js
```

## 認證

建議用 API token。建立 token 需要登入會話：

```js
import { HivemindClient } from '@hivemind/sdk';

const session = await HivemindClient.login('http://127.0.0.1:8082', username, password);
const { api_token } = await session.createToken('nightly', { expiresInDays: 30 }); // 只會回傳一次
const client = new HivemindClient('http://127.0.0.1:8082', process.env.HIVEMIND_TOKEN);
```

## 執行一個函式

```js
const taskSource = 'let x = get(input, "n");\nx * 2;';
const report = await client.dryRun({ taskSource, inputJson: '{"n": 21}' }); // 本機試跑，不扣款
if (!report.success) throw new Error(report.error);
await client.submitTask({
  taskId: 'double-21', taskSource, inputJson: '{"n": 21}', maxCpt: report.quote.required_max_cpt,
});
const task = await client.waitForTask('double-21');
console.log(task.status, await client.taskLog('double-21'));
```

WebAssembly 程式（`wasm32-wasip1`）用 `submitWasmTask`。

## 批次與管線

```js
const job = await client.createJob({ taskSource, inputs: [{ n: 1 }, { n: 2 }], perItemMaxCpt: 10 });
await client.waitForJob(job.job_id);
for await (const item of client.iterJobItems(job.job_id)) console.log(item.index, item.state, item.output_preview);
```

`waitForJob` 也能等管線（傳入 `pipeline_id`）。等待途中 Master 或 Nodepool 暫時無法回應時會繼續等，直到 `timeoutMs`；可以傳入 `signal` 提早停止等待，工作本身不受影響。

## 聊天

```js
for await (const chunk of client.streamChatCompletions({ model, messages })) {
  process.stdout.write(chunk.choices[0]?.delta?.content ?? '');
}
```

- 回答中途斷掉時，迴圈會在已收到的內容之後丟出 `HivemindError`，不會當成正常結束。
- 提早離開迴圈或中止 `signal` 會關閉連線，模型隨即停止，只計算已送出的部分。

## 錯誤

所有失敗都丟出 `HivemindError`：`status` 是 HTTP 狀態碼（連不上或連線中斷時為 `0`），`code` 是伺服器的錯誤代碼。等待逾時是它的子類別 `WaitTimeout`。

## 測試

```bash
cd sdk/js && npm test
```
