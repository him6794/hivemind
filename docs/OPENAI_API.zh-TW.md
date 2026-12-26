# 用 OpenAI 相容的工具連到 Hivemind

Master 提供與 OpenAI 相容的介面，編輯器外掛、聊天程式與 OpenAI SDK 只要改兩個設定就能使用：

| 設定 | 值 |
|---|---|
| Base URL | `http://127.0.0.1:8082/v1`（你自己的 Master） |
| API key | Hivemind 的 API 權杖（`hmk_…`），在 Master UI 的「API 權杖」建立 |

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8082/v1", api_key="hmk_…")
model = client.models.list().data[0].id
for chunk in client.chat.completions.create(
    model=model, messages=[{"role": "user", "content": "你好"}], stream=True
):
    print(chunk.choices[0].delta.content or "", end="")
```

> 提示內容會以明文交給執行模型的 Worker。只想用自己的裝置時，加上標頭 `X-Hivemind-Own-Devices-Only: true`。

## 路由

| 路由 | 說明 |
|---|---|
| `GET /v1/models` | 目前有 Worker 能服務的模型，附每百萬 token 的 CPT 價格與長度上限 |
| `GET /v1/models/{id}` | 單一模型；沒有 Worker 提供時回 404 |
| `POST /v1/chat/completions` | 聊天，支援串流 |
| `POST /v1/completions` | 直接續寫文字，支援串流 |

## 支援的欄位

`model`、`messages`、`prompt`、`max_tokens`（或 `max_completion_tokens`）、`temperature`、`top_p`、`stop`、`stream`。

- 沒有指定 `max_tokens` 時最多產生 512 個 token；被截斷時 `finish_reason` 是 `length`。
- 訊息內容只接受文字，可以是字串或 `text` 片段清單；圖片會被拒絕。`developer` 角色視為 `system`。
- `prompt` 是一段文字，或只含一段文字的清單。

以下選項會改變答案，但目前做不到，所以回 400 `unsupported_parameter`，不會假裝成功：
`n` 大於 1、`best_of` 大於 1、`echo`、`suffix`、`logprobs`、`text` 以外的 `response_format`、強制呼叫工具的 `tool_choice`。

其他欄位（例如 `seed`、`presence_penalty`、`tools`）會被略過。模型不會呼叫工具，只會用文字回答。

## 計費與中斷

- 只計算實際送出的 token。關閉連線會停止模型，後面的部分不收費。
- 串流的最後一段帶有 `usage`；`hivemind_timing` 是第一個 token 的等待時間與每秒 token 數。
- 回答中途失敗時，串流會送出 `{"error": {...}}` 事件，而且沒有 `[DONE]`。

## 錯誤

所有失敗都使用 OpenAI 的格式 `{"error": {"message", "type", "code"}}`：

| 狀態碼 | `code` | 意思 |
|---|---|---|
| 400 | `invalid_request`、`unsupported_parameter`… | 請求有誤 |
| 401 | `invalid_api_key` | 權杖缺少、錯誤或已撤銷 |
| 402 | `insufficient_quota` | CPT 餘額不足 |
| 404 | `model_not_found` | 沒有這個模型 |
| 429 | `rate_limit_exceeded` | Worker 都在忙，稍後重試 |
| 503 | `upstream_unavailable` | 暫時連不到網路 |

## 選擇執行的裝置

用 HTTP 標頭指定，全部可省略：

| 標頭 | 值 |
|---|---|
| `X-Hivemind-Own-Devices-Only` | `true` 時只用自己帳號的裝置 |
| `X-Hivemind-Target-Worker` | 指定一台 Worker |
| `X-Hivemind-Device-Tag` | 指定有此標籤的裝置 |
| `X-Hivemind-Hardware` | `cpu`、`gpu` 或 `npu` |
