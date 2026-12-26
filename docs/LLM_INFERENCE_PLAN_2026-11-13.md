# LLM 推理提供者方案（v0 設計草案）

日期：2026-11-13
狀態：2026-12-01 的現況見第 13 節。2026-12-12 的編譯與測試結果見第 13.5 節（整個 Rust workspace 與前端皆已編譯、測試通過；端到端 smoke 仍未執行）。第 12 節是 2026-11-13 的本機 CPU 實測紀錄。第 1 節是營運者在 2026-11-13 的決定；第 10 節是尚未決定的事項，每項附建議。

## 1. 已決定的方向

- **資料不保密。** 服務提供者可以看到 prompt 與輸出。使用者送出前必須看到這項說明（揭露方式見第 10 節第 6 項）。
- **推理核心是 llama.cpp**，版本釘選，模型格式為 GGUF。
- **裝置由提供者自行選擇**：CPU、GPU，或兩者都提供。系統同時支援兩種裝置。
- **模型由提供者預先載入。** 節點只能服務自己已完整持有、並通過驗證的模型。
- **只收有開源授權的模型**（「開源」的定義見第 10 節第 5 項）。
- **分發採私有 overlay swarm，使用 BitTorrent 協定語意**（infohash、piece hash、tracker、seed）。
- **模型只有在 tracker 上至少有一個在線 seed 時才可服務。** 新模型由營運者先做種；之後其他節點取得模型，也能成為 seed。
- **提供服務的節點必須同時做種，種子不給 CPT。**
- **上傳量多的節點，路由時優先。** 實作條件與時程見第 6 節。
- **CPT**：hcode 計價不變。LLM 依 token 計價，使用模型級定價表。
- **對外介面**：統一的外部 API，使用既有 API key（建議與 OpenAI 相容，見第 7 節）。

## 2. 與既有政策的關係

- `docs/PUBLIC_NETWORK_LIMITATIONS.md` 開頭（第 10–11 行）：公開網路範圍不含 general-compute 路由（OCI、GPU、ONNX）。「General compute, GPU, and ONNX」一節規定 Linux 需要 rootless OCI 邊界，原生 Windows 不提供。LLM 推理上線會擴大這個範圍，該文件必須同步更新。
- `docs/NEXT_RELEASE_AUDIT_2026-11-02.md` 第 235 行：沒有真實沙箱、相容性、成果與成本數據前，不應擴張成「任意 GPU／LLM 雲」。本方案限定固定目錄與固定 runtime，不接受使用者的程式或自訂模型，範圍上不是任意 LLM 雲；沙箱與成本數據仍需 spike 取得（第 11 節）。
- `PUBLIC_NETWORK_LIMITATIONS.md` 規定 managed GPU 操作固定，不接受使用者提供的原生程式碼。本方案的 prompt 是資料，不是程式碼，與此規定相符。
- 同一份 audit 第 239 行：公網 Worker 不保證輸入保密。本方案的「資料不保密」與此一致，但需要在產品介面與文件中明示。

## 3. 倉庫現況（2026-11-13 核實）

- **沒有可運作的 BitTorrent tracker 或 seeder。** `docker-compose.yml` 的 nodepool 服務有 6969、6881 兩個埠與 `TORRENT_*` 變數，但 Rust crates 只在 `hivemind-rs/crates/config` 中解析 `tracker_listen_addr`、`seed_listen_addr`、`bt_dir`、`announce_url`，沒有任何程式使用這些值，也沒有 infohash 或 piece 處理。swarm 必須新建，或引入函式庫。
- **既有的 overlay 分發**：`hivemind-rs/crates/worker-executor/src/hcode_p2p.rs` 與 `hivemind-rs/crates/artifact-peer`。它們能從 probe 過的 overlay 來源下載，逐 chunk 與整檔驗證，並提供 Windows 轉送（`hivemind-rs/crates/client-runtime` 的 `expose_overlay_tcp_port`）。但不能直接拿來分發模型：
  - `CHUNK_BYTES` = 1 MiB，`MAX_FILE_BYTES` = 64 MiB（`executor-rs/crates/general-compute-runtime/src/hcode_artifacts.rs`）。
  - 每個 chunk 都要向 Nodepool 申請一次 read lease（`IssueHcodeReadLeaseRequest`，`proto/hivemind.proto`）。這是為私有 hcode artifact 設計的授權模型；數 GB 的模型會產生數千次 Nodepool 呼叫。
  - 可重用：overlay 監聽、Windows 轉送、probe、逐段驗證。不能直接重用：檔案大小上限、chunk 大小、每 chunk 的授權。
- **`executor.max_concurrent_tasks`（預設 4）只在 config 中定義，沒有程式讀取。** LLM 服務需要真正的並行上限與記憶體准入控制，必須先補。
- **`torrent` 欄位是 JSON 輸入字串**（`docs/HIVEMIND_MANUAL.zh-TW.md` 第 431 行），不是 BitTorrent 套件。模型分發的命名應避開 `torrent`，例如 `model_catalog`、`model_swarm`。

## 4. 模型目錄與簽章

- 目錄由 Nodepool 簽發。每筆模型包含：
  - `model_id`、版本、GGUF 檔名、檔案大小、量化格式、context 長度
  - GGUF 整檔的 SHA-256
  - BitTorrent `infohash`，以及 piece 長度與 piece hashes
  - 所需記憶體（CPU RAM 或 CUDA VRAM，依裝置分列）
  - llama.cpp 的釘選版本
  - 授權：SPDX 識別碼、授權全文的 SHA-256、署名與 NOTICE 文字
  - 價格：每百萬輸入 token 與每百萬輸出 token 的 CPT（整數）。計費以 100 萬 token 為區塊，預扣，見第 8 節。
- 目錄簽章金鑰與執行 token 的簽章金鑰分開。
- 節點驗證順序：目錄簽章 → infohash → piece hash → 整檔 SHA-256。任一步失敗即丟棄該檔案並回報。
- 目錄的任何欄位變動（包括價格）都發新版本。進行中的請求依接受當時的價格結算。
- 模型檔不適用 hcode artifact 的上限（64 MiB、16 個）。模型需要獨立的上限：單檔大小與每節點的儲存配額。

## 5. 分發：私有 overlay swarm

- **網路**：Headscale overlay（`hivemind-rs/crates/vpn-service`）。peer 的監聽與連線只在 overlay IP 上進行，不接公網 DHT、LSD 與 PEX。
- **Tracker**：放在 Nodepool。Nodepool 是唯一的信任權威（`AGENTS.md`）。announce 必須帶 Nodepool 簽發的節點身份；tracker 只回傳已登錄、在線、且以 seed 身份持有同一 infohash 的節點。
- **協定**：BitTorrent 核心協定（BEP-3）的子集，實作於 `hivemind-rs/crates/model-swarm`。未評估外部 Rust 函式庫。理由：私有 swarm 不需要 DHT、PEX 與擴充協定，自寫子集可以在每個訊息上檢查長度與位置，且測試能在本機完成。若之後要換函式庫，介面以 `Metainfo`、`download`、`SeedServer` 隔離。
- **是否真的需要 swarm**：若只有 2 到 3 個 seed，從 seed 以 HTTP range 下載可能已足夠。swarm 的價值在節點數增加之後。S2 必須比較兩者，不預先假設。
- **Windows**：inbound 做種使用既有的 overlay 轉送路徑。此路徑尚未在跨主機 overlay 上實測（見 S2）。
- **第一方 seed**：至少兩台，位於不同主機。不放在既有的 Orange Pi（依營運記錄，該主機只承擔 Nodepool、Website API 與 Headscale）。

## 6. 服務資格、種子與上傳優先

- **服務資格**：節點要接受某模型的請求，必須同時符合：
  1. 完整持有模型檔，並通過第 4 節的驗證；
  2. 在 tracker 上以 seed 身份在線（這一條就是「提供服務也要做種」）；
  3. 所需裝置與記憶體可用，且未超過並行上限。
- **種子不給 CPT。** 種子是服務資格的一部分，不另外計價。
- **上傳優先（建議分兩步）**：
  - BEP-3 的 `uploaded` 計數由客戶端自報，不能直接當分數。
  - 若要計分，上傳量必須以下載端簽名的收據計算，並限制：只計入不同帳號的下載端；每對節點有上限；收據有時間窗。
  - 建議 v0 只實作服務資格，不實作上傳優先。收據與防刷規則完成後，再以 tie-breaker（同條件下優先）加入。若要 v0 就給強權重，需先決定第 10 節第 10 項。
- **失敗處理**：節點在第一個 token 前失敗，請求轉給下一個候選，不計費。

## 7. 推理執行、隔離與對外介面

- **請求路徑**：Master 對外接收請求；Nodepool 負責准入、額度預扣與結算、路由；服務節點執行並回傳結果。Master 不直接存取資料庫，維持既有邊界。
- **runtime**：Hivemind 提供已建置、並釘選 hash 的 llama.cpp 執行檔（CPU 與 CUDA 各一）。提供者不能替換。
- **介面**：每個模型一個 `llama-server` 行程，綁定 `127.0.0.1`。金鑰每次啟動隨機產生，以環境變數 `LLAMA_API_KEY` 傳入，不放在命令列。啟動後先確認未帶金鑰的請求回 401，否則啟動失敗。請求走 `/completion`，關閉 prompt cache，token 數取自回應的 `tokens_evaluated` 與 `tokens_predicted`。不採用每次請求都啟動一個行程的做法，因為每次都要重新載入模型。
- **隔離**：Linux 依 `PUBLIC_NETWORK_LIMITATIONS.md` 的既有規格：rootless OCI、唯讀根檔系統、模型唯讀掛載、無網路、cgroup 的記憶體與 CPU 上限、seccomp。
- **資料不保密仍需隔離**：prompt 不是程式碼，但它是不可信輸入，會經過 llama.cpp 的 tokenizer 與 chat template 解析。GGUF 解析與模板處理是需要持續追蹤上游公告的攻擊面，版本釘選與隔離都必要。
- **Windows**：原生 Windows 不套用 Linux rootless OCI 政策（第 10 節第 7 項維持不變）。Windows 另有一套 AppContainer 沙箱，`Required` 在 Windows 上使用它，細節與目前狀態見 `docs/WINDOWS_LLM_SANDBOX_2026-12-02.md`。尚未編譯、未實測，公開承接仍關閉。
- **並行與記憶體**：Worker 必須實際讀取並行上限（目前未讀取，見第 3 節）。接受請求前，依模型大小與 KV cache 估算記憶體需求，超過就拒絕。
- **裝置**：v0 目標為 CPU 與 CUDA。本次只建置與驗證 CPU（見第 12 節）。Vulkan 等其他後端留待之後。
- **對外介面（建議）**：Master 提供與 OpenAI 相容的 `POST /v1/chat/completions` 與 `GET /v1/models`，支援串流，認證使用既有 API key。`/v1/models` 列出目錄中至少有一個在線 seed 的模型與價格。

## 8. 定價與計費

- **hcode 不變**：`usage_units_per_cpt` 仍為 1（`executor-rs/crates/managed-function-runtime/hcode-semantics.json`）。
- **價格表**：目錄中以模型為單位，兩個單價，每百萬 token 的 CPT（整數）：輸入一個、輸出一個。
- **計費單位是區塊**：輸入與輸出各自以 1,000,000 token 為一個區塊，各有獨立的額度與單價。帳戶買的是額度，不是單次請求的費用。
  - 第一次請求時預扣 1 個輸入區塊（以輸入單價計）與 1 個輸出區塊（以輸出單價計）。
  - 額度用完時才扣下一個區塊。確切的判斷是：已付額度蓋不住下一個請求的保留量時扣款，不是剛好歸零才扣。原因是請求不能在生成中途補扣。因此未用的已付額度，低於一個區塊加上一次保留量。
- **保留**：每個請求先保留 `context_length` 個輸入 token 與 `max_new_tokens` 個輸出 token。伺服器不接受放不進 context window 的 prompt，並以 `n_predict` 限制輸出，兩個上限都不會被超過，不需要 tokenizer 就有上限。保留以 token 計，不以 UTF-8 位元組數估計：文字正規化會改變位元組長度，這個上限不安全。
- **結算**：完成後，保留量與實際用量的差額退回額度。失敗且未產生 token 的請求全數退回，不收費。實際用量超過保留量時，結算失敗，保留量維持已用，視為故障，不靜默放行。
- **舊公式的修正**：先前以 `cost(context_length − max_new_tokens, max_new_tokens)` 保留金額，只有輸出單價不低於輸入單價時才是上限。prompt 本身可以佔滿整個 window（此時 completion 為 0），輸入單價較高時會低估。分開保留後不需要這個假設。
- **供應端入帳（2026-12-24）**：依實際用量與核准當下的單價計算，平台留 10%。不足 1 CPT 的部分按供應者累積，滿 1 CPT 才入帳，並寫入 `ledger_entries`（`llm_provider_credit`）。服務自己帳號的請求不入帳。
- **中斷的串流（2026-12-24）**：只計已送到使用者的部分。輸出以送達的片段數計（每段至少一個 token），輸入以每 4 位元組一個 token 估算；沒有送出任何內容則全退。
- **回報值上限**：Worker 回報的 token 數不得超過內容長度允許的上限；超過保留量仍視為故障。
- **併發**：admission 必須與扣款、寫回額度在同一個資料庫交易內完成。否則兩個請求可能同時看到足夠的額度。
- **token 計數**：prompt tokens 取自服務節點回報的 `tokens_evaluated`（關閉 prompt cache 後即完整 prompt）。已在本機以 `llama-tokenize` 交叉驗證：`The capital of France is` 為 5 個 token，與回報值相符。Nodepool 抽樣重算仍未實作（第 9 節）。
- **CPT 不可兌換**（`PUBLIC_NETWORK_LIMITATIONS.md`）。供應端收到的 CPT 只能在 Hivemind 內花用，因此參與動機來自自己也會消費。這是互助模型，不是外部市場。若要吸引只供應算力、不消費的節點，需要真實成本補貼或兌換機制，那是另一個產品決策。
- **營運者的真實成本**：第一方 seed 主機、參考驗證節點（第 9 節）、電力。
- **跨產品套利**：hcode 與 LLM 的價格彼此獨立，供應者可把裝置在兩者之間轉移。v0 接受此行為，並監控各產品的供應量。

## 9. 驗證（未解決，主要風險）

- 同一模型在不同 CPU、GPU、量化格式或 llama.cpp 版本下，輸出不保證逐位元相同。hcode 的副本共識不適用。
- 候選方案：
  - **teacher forcing 抽樣**：由營運者的參考節點，對提供者回傳的 token 序列計算 logprob 與 top-k 一致性，超過門檻者標記。
  - **模型檔 hash**：只能證明節點載入了正確的檔案，不能證明推理確實用該檔案執行。
  - **聲譽與申訴**：最弱，只能作輔助。
- 在 S1 量化門檻之前，LLM 費用不應描述為「已驗證的推理結果」。
- S1 必須回答：同模型 CPU 與 GPU 的一致性門檻；Q4_K_M 與 Q8_0 是否可區分；誤判率多高；溫度 0 與大於 0 的結果是否需要不同門檻。

## 10. 未決事項（需營運者決定）

1. **CPT 來源與回收**：系統池的補充來源、平台費用的去向，以及 CPT 不可兌換時，供應成本由誰補貼。
2. **價格數值**：每個模型的輸入與輸出單價，以及是否依裝置分價。建議先依模型，不依裝置。計費單位已定（第 8 節），數值仍未定。
3. **第一方 seed**：每個模型的數量與位置。建議至少兩台、不同主機。
4. **目錄簽章金鑰**：保管方式與輪替。建議與執行 token 金鑰分開，並離線保管。
5. **授權規則**：「開源」以 OSI 核可的授權為準，還是也接受 open-weight 自訂條款（例如 Llama 或 Gemma 的條款）？建議 v0 只收 OSI 核可授權。授權以模型版本為單位判斷，不以家族判斷，同一家族的不同版本授權可能不同。
6. **資料不保密的揭露**：建議在建立 API key 時強制確認一次，並在 API 文件與 Master UI 中標示。是否每次送出都再確認，由營運者決定。
7. **Windows 供應者**：建議 v0 只收 Linux，符合現行政策。若要接受 Windows CPU，需先修改 `PUBLIC_NETWORK_LIMITATIONS.md`，並承擔明示的風險。
8. **驗證的參考節點**：由誰營運、硬體規格、抽樣比例。
9. **token 計數的分工**：是否接受第 8 節的分工。
10. **上傳分數的防刷規則**，以及是否在 v0 使用上傳優先（第 6 節）。
11. **輸入與輸出分開計價**：目前兩種 token 各自成區塊、各自計價（第 8 節）。若要改成單一的 100 萬 token 區塊，需要一個統一單價，目前的價格表沒有。建議維持分開。
12. **未用完的額度**：是否到期、帳戶停用時是否退費。建議 v0 不到期、不退費；停用的處理另訂。
13. **串流中途失敗**：已產生部分 token，但服務節點未回報用量時，以保留量全數計入，或以服務節點回報為準。建議先保守計入保留量。回報的用量仍是主張，需要抽樣核對（第 9 節）。
14. **額度範圍**：每個帳戶每個模型一個額度（建議），或跨模型共用。跨模型共用需要第 11 項的統一單價。

## 11. Spike

（S1 的 CPU 部分與 S2 的 loopback 部分已完成，見第 12 節。）

- **S1：推理與驗證**（雙 RTX Ada 的 Linux GPU 測試機；需使用者同意）。CPU 部分已在本機完成，見第 12 節；GPU 與驗證門檻尚未進行。
  - 釘選 llama.cpp 版本，建置 CUDA 與 CPU 版本。
  - 2 個候選模型（授權先從模型卡與授權檔確認）× Q4_K_M、Q8_0。
  - 量測 tokens/s、首 token 延遲、VRAM 與 RAM 峰值。
  - 量測 CPU 與 GPU 之間的 teacher-forcing top-k 一致性；量測 Q4_K_M 與 Q8_0 的可區分性與誤判率；溫度 0 與大於 0 分開量測。
- **S2：分發**（至少兩台主機，跨 overlay）
  - 比較 1 個 seed 與 3 個 peer 的下載時間，並與 HTTP range 從 seed 下載比較。
  - 驗證 piece hash 失敗時的處理與 peer 封鎖。
  - 在 Windows 主機上驗證 inbound 做種的轉送路徑。
- **S3：成本**：以 S1 的吞吐量與實測功耗（或以 TDP 估算）計算每百萬 token 的成本。
- **進入實作的條件**：S1 的驗證門檻可接受；S2 有跨主機數據並選定協定；S3 有成本估算；第 10 節的第 1、5、7 項已決定。

## 12. 實作狀態（2026-11-13，本機）

新增三個 crate，尚未提交（`hivemind-rs/Cargo.lock` 與 `Cargo.toml` 有對應變更）：

- `hivemind-model-catalog`：目錄 schema、先驗簽再解析的 Ed25519 驗證、授權白名單（六個 OSI 核可的 SPDX）、整數價格表與區塊計費的預扣額度帳本（`BlockQuota`）。22 個測試。
- `hivemind-model-swarm`：嚴格 bencode（只接受規範形式）、單檔 metainfo（`private=1`）、BEP-3 訊息子集（每個長度先檢查再配置）、seed（只服務 piece 範圍內的區塊）、leech（每個 piece 先驗 SHA-1 再寫入；失敗的來源被丟棄，piece 釋放給其他來源）、記憶體內的 tracker 登錄（TTL 與上限）。30 個測試，包含：損毀的 seed 不會讓檔案被發佈，只送 keep-alive 的 peer 無法拖住下載。
- `hivemind-llm-runtime`：runtime manifest（釘住 llama.cpp 套件的每個檔案；多出、缺少或為符號連結的項目都會失敗）、隔離政策（`required` 目前一律拒絕啟動）、loopback 上的 llama-server（每次啟動隨機金鑰、啟動時確認未帶金鑰的請求回 401、`no_proxy`、行程隨物件釋放）、`llm-local` CLI。11 個單元測試，另有一個需要環境變數的真實伺服器測試（已通過）。

`cargo fmt`、`cargo clippy --all-targets -- -D warnings`（三個 crate）與 `cargo check --workspace --locked` 通過。

實測（本機 Windows 11，CPU，預設 4 threads；模型與套件皆取自官方來源，並以 SHA-256 核對）：

| 項目 | 結果 |
|---|---|
| 套件 | llama.cpp b12110（v0.9.0 指向的 build），Windows CPU，zip SHA-256 `98901e32…`，52 個檔案 |
| 模型 | SmolLM2-360M-Instruct Q8_0，386,404,992 bytes，Apache-2.0（官方 GGUF repo） |
| swarm 下載（release，loopback，1 個 seed） | 369 個 piece，0 個被拒，35.4 MiB/s，10.4 s；整檔 SHA-256 與目錄相符 |
| swarm 下載（debug build，參考） | 20.3 MiB/s |
| 推論（release） | 生成約 65 tok/s，prompt 約 151 tok/s；`llm-local run` 整個指令約 2.9 s（含模型 SHA-256 與 runtime 檔案核對） |
| 確定性 | temperature 0、seed 相同時，兩次輸出逐字相同 |
| prompt token 數 | 5，與 `llama-tokenize` 相符 |
| 計價 | 首次請求預扣 1 個輸入區塊（50 CPT）與 1 個輸出區塊（200 CPT），共 250 CPT。實際用量 5 個輸入、32 個輸出 token，結算後剩餘 999,995 與 999,968 token |
| 超過 context window 的 prompt | 伺服器回 HTTP 400，`llm-local` 不輸出結果，因此不計費 |

失敗關閉的檢查（均已實測；全部在啟動伺服器之前失敗，行程無殘留）：

- 簽章後改價格：驗簽失敗。
- 錯誤的公鑰：驗簽失敗。
- 簽章端也拒絕非白名單授權。
- 模型檔最後 1 個位元組改動：拒絕。
- runtime 目錄多出一個 DLL：拒絕。
- 預設隔離政策 `required`：拒絕啟動。
- `--context` 大於目錄的 context window（8,192）：拒絕啟動。輸入保留依賴這個上限。

實作中發現並修正的問題：

- llama-server 讀取金鑰的環境變數是 `LLAMA_API_KEY`。最初寫成 `LLAMA_ARG_API_KEY`，伺服器沒有強制金鑰；啟動時的自我檢查擋下了它。修正後通過。
- 價格單位改為每百萬 token（第 8 節）。
- 保留金額的上限假設（第 8 節）：舊公式只在輸出單價不低於輸入單價時成立，已改為分開保留。
- 保留金額不用位元組數估計 prompt token（第 8 節）。
- 自我檢閱時發現三個問題並已修正並加測試：只送 keep-alive 的 peer 會讓下載掛住；accept 暫時失敗會停掉整個 seed；符號連結可被當成一般檔案。

尚未完成：

- Nodepool、Master、Worker 的串接：gRPC 協定、DB 表、排程、額度預扣與結算（需在交易內完成）、`/v1/chat/completions` 路由。需要先定第 10 節第 1、2 項。
- 真正的沙箱後端（rootless OCI，`IsolationPolicy::Required`）。在它完成前，只能用 `unsafe-dev-host`，且只能在自己控制的機器上使用。
- tracker 的 HTTP 服務與節點身份驗證。目前只有記憶體內的登錄，尚未接到任何服務。
- seed 的服務資格強制、上傳計數與收據（第 6 節）。目前只記錄 `uploaded_bytes`，未強制。
- 驗證（第 9 節）、GPU 量測（S1 的 GPU 部分）、跨主機 overlay 測試（S2）與 Windows 轉送。
- 續傳：失敗後 `.part` 會保留，但再次下載會截斷重來。
- 效能：每個 peer 一次只處理一個 piece，每個連線在途請求上限為 8（16 KiB 區塊）。這是 35 MiB/s 的限制來源之一，與 HTTP 比較前需先調整。
- `LLAMA_API_KEY` 經環境變數傳入，同一使用者的其他行程可以讀到。開發政策可接受；提供者環境需改用權限受限的金鑰檔，或在沙箱內傳遞。

## 13. 實作狀態更新（2026-12-01）

本節的實作已通過編譯與單元測試（見 13.2）；端到端 smoke 尚未執行。第 12 節仍是 2026-11-13 的 CPU 實測紀錄，數據不變。

### 13.1 本次實作

- **目錄 v2**（`hivemind-model-catalog`，schema `hivemind-model-catalog/v2`）：`backends[]` 列出後端模組（裝置類別、模組 ABI 版本、引擎與版本、模組檔名、套件 zip 與其 swarm infohash）；`models[]` 每筆含 `artifact_format`、量化標籤、`context_length`、`ram_bytes`、GGUF 與 swarm 資訊。仍由 Nodepool 以 Ed25519 簽發。
- **後端模組 ABI v1**（`hivemind-llm-backend-abi`）：C ABI，模組是 `cdylib`（Windows `.dll`、Linux `.so`），請求與回應以 JSON 傳遞。模組端以 `export_llm_backend!` 實作，panic 不跨越 FFI 邊界；host 端以 `libloading` 載入。目前唯一的模組是 `hivemind-llm-backend-llamacpp`（`llamacpp-cpu`，llama.cpp b12110）。
- **後端套件**：zip 內含模組、引擎檔案與 `manifest.json`（`hivemind-llm-runtime-manifest/v1`）。安裝前核對目錄的大小與 SHA-256、manifest 的釘選，以及 manifest 列出的每個檔案；多出或缺少的檔案都會失敗。安裝到 `<LLM_HOST_MODELS_DIR>/backends/<backend_id>/<sha256>/`。Worker 依 `HardwareInventory`、`LLM_HOST_GPU` 與 `LLM_HOST_BACKEND` 選出一個後端，只下載它。
- **模型分發**：沿用第 5 節的 BEP-3 子集，新增 `SeedHub`（單一監聽埠，依 infohash 分派）。Worker 啟動模型時若本機缺檔，從 seed 下載，每個 piece 先驗 SHA-1 才寫入，整檔再以目錄的 SHA-256 核對。Nodepool 的 `SwarmTracker` 只回傳目錄中列出的 infohash，未知的 infohash 一律拒絕。
- **服務資格與路由**：候選節點必須在 tracker 上以 seed 身份在線（第 6 節第 2 項）。Tier 2 的請求被拒絕，`route_mode=distributed` 也被拒絕（不再默默當成單機執行）。其他擁有者的回應標示為 Tier 1。路由權重納入 `NodeReputationTracker::routing_weight`、實測 RTT 與 token 速率（EWMA，權重 0.3）；in-flight 以（節點、模型）計數；輸出上限在每個目標上夾緊。LAN 直連層仍未啟用（本次未處理）。
- **上下文與 max_tokens**：Worker 讀 GGUF 標頭估算 KV cache，`plan_context` 依可用的 RAM 或 VRAM 算出每個 slot 的視窗與 `max_output_tokens`。視窗不再由目錄的 `context_length` 或 `LLM_HOST_CONTEXT` 決定：只受記憶體與模型的訓練上限限制；`LLM_HOST_CONTEXT` 若設定，僅作上限。llama-server 的 `-c` 為視窗 × slot 數。Nodepool 取各在線 Worker 的最大值作為模型層級的上限（0 表示未知），由 `/v1/models` 列出。Master 聊天頁的「最多輸出 token 數」以此為上限；未填時送出 512，與 Master 原有預設相同。
- **KV cache 統一 q8_0**：K 與 V 皆為 q8_0，每 token 的大小為 `Σ 各層的 KV 頭數 × (⌈key 寬/32⌉ + ⌈value 寬/32⌉) × 34` 位元組（q8_0 的每 32 個值為一個 34 位元組的區塊）。llama-server 以 `--cache-type-k q8_0 --cache-type-v q8_0 --flash-attn on` 啟動；量化的 V 快取需要 flash attention。
- **記憶體准入**：每個模型規劃前，可用記憶體取自 Worker 最新的系統回報（每次調整託管集合前更新），再扣除已託管模型的規劃用量（權重、工作記憶體與 KV cache）。權重加工作記憶體放不下時，下載前就拒絕。系統回報可能已反映已託管模型的用量，因此扣除是保守的：多模型同時託管時，視窗會比實際可用的小。
- **量化標註**：目錄中的量化標籤經驗證後，出現在 `/v1/models`、Master 聊天頁的模型選單、非串流回應的 `hivemind` 物件，以及 Worker 的資源頁。
- **Worker 資源頁**：顯示後端、每個模型的量化、輸出上限，已託管時顯示上下文 token 數，以及狀態。`unapplied_limits` 列出的上限標示為「尚未生效」：VRAM 上限只在模型跑在加速器上時生效；磁碟與頻寬上限在模型主機掛上後生效。
- **同一模型的多個量化版本**（Q8_0、Q4_K_M 等）：目錄新增必填欄位 `family`，同一家族的版本是彼此的替代品，每個家族只託管一個。自動模式依檔案大小由大到小排列，第一個視窗達 `PREFERRED_MIN_WINDOW`（4096）的版本被託管；都達不到時，採用視窗最大的版本。手動模式每個家族只能勾一個版本；若同時選到多個，託管時同樣只取一個，其餘標示為「此模型已由另一個版本提供」（`skipped`）。同一家族中 `(family, quantization)` 不可重複。

### 13.2 驗證狀態

- 語法：`rustfmt --edition 2021 --emit stdout` 對 12 個 crate 的根模組通過（只檢查語法與模組檔案是否存在，不做型別檢查）。
- 編譯與測試（2026-12-01，cargo 一次只跑一個程序，全部經 `smoke\cargo-watch-r14.ps1`，執行期間最低可用提交記憶體 5.7 GB）：`test` 通過：`hivemind-llm-runtime` 49 項、`hivemind-model-catalog` 41 項、`hivemind-llm-host` 54 項、`hivemind-worker-executor` 254 項（1 項忽略）、`hivemind-node-manager` 的 `llm_control` 18 項。`check --tests` 通過：`hivemind-llm-runtime`、`hivemind-model-catalog`、`hivemind-llm-host`、`hivemind-worker-executor`、`hivemind-node-manager`、`hivemind-bin`，以上各 crate 的最新一次編譯皆無警告。
- 驗證時發現並修正：`node-manager` 匯入 `llm-verifier` 的路徑（型別在 `reputation` 模組內）；`llm-host` 的 distribution 測試前提有誤（描述函式已釘住摘要，測試改用未釘住的摘要）；`llm-runtime` 小型主機測試的預期值（q8 下視窗超過 4,096 的輸出上限，改用約 2,900 token 的情境）。另移除未使用的 `gpu_mode` 欄位與匯入，並將 `announce` 與 `PeerMeta` 的可見性對齊。
- 同日後續：GPU 分層估算改用 GGUF 表頭的 q8_0 KV 大小（新增一項測試，`llm-runtime` 共 49 項）。以 rustfmt 格式化本功能的 Rust 檔案（不含其他分支上無關的既有變更）。clippy 對 `llm-backend-abi`、`llm-backend-llamacpp`、`model-catalog`、`model-swarm`、`llm-runtime`、`llm-host`、`worker-executor`、`node-manager` 無警告；修正的項目為 llamacpp 的 doc comment，以及 `SwarmTracker::announce` 的參數數量（改以 `AnnounceReport` 收納）。
- 前端：Worker UI 的 `node --test` 107 項通過；Master UI 的 `node --test` 128 項通過（含譯文覆蓋測試）。Master UI 聊天頁的 JSX 以 esbuild 解析通過，尚未執行 `vite build`。

### 13.3 尚未完成

- 其他裝置的後端模組（NVIDIA、AMD、Intel、NPU 等）：只有介面與選擇邏輯，模組尚未建置。
- GPU 分層估算（`compute_safe_offload_plan`，`llm-runtime/src/server.rs`）已改為使用 GGUF 表頭的 q8_0 KV 大小。CPU 路徑不經過此函式（`GpuBackend::Cpu` 不做分層）；加速器的實際執行尚未驗證。
- 端到端 smoke 需要營運者操作：
  1. （已完成，見 13.4）以 v2 格式簽發目錄，每個模型都要有 `family`；要測試 Q4/Q8 的選擇，需在目錄中放入同一家族的兩個版本，各自有 GGUF、infohash 與 metainfo；
  2. （已完成，見 13.4）metainfo 檔以 `<infohash>.metainfo` 命名，放入 `LLM_HOST_METAINFO_DIR`；
  3. （已完成，見 13.4）後端套件以 `llm-local package-backend` 打包；
  4. （已完成，見 13.4）新的啟動腳本 `start-smoke-v2.ps1` 已設定 `LLM_HOST_MODELS_DIR`、`LLM_HOST_METAINFO_DIR`、`LLM_HOST_BACKEND`、`LLM_HOST_SEED_LISTEN`、`LLM_HOST_SEED_ADVERTISE`；舊的 `LLM_HOST_RUNTIME_*` 已不再讀取；
  5. 以 `PublishModelCatalog`（管理員權杖）把 v2 目錄發布到執行中的 Nodepool，然後重新啟動 Nodepool 與 Worker。此步會中斷執行中的服務，需先取得同意。
- 第 6 節的上傳優先與收據、第 9 節的驗證，仍未實作（與 2026-11-13 相同）。

### 13.4 v2 操作產物（2026-12-01）

已產生在 `E:\hivemind-coord\out\agent-claude\smoke\v2\`，與現行 smoke 分開，沒有覆寫任何既有檔案：

- `catalog\catalog.json`、`catalog.sig`：v2 目錄（generation 1），以 `llm-local sign-catalog` 簽署，`verify-catalog` 驗證通過。模型為 `smollm2-360m-instruct-q8_0`（Q8_0）與 `smollm2-360m-instruct-q4_k_m`（Q4_K_M），同屬 `family` `smollm2-360m-instruct`；後端為 `llamacpp-cpu`。
- `store\`：Q8_0 GGUF（官方檔，SHA-256 `48ab3034…`，與 Hugging Face 公布的值相符）；Q4_K_M GGUF，由官方 Q8_0 以 `llama-quantize --allow-requantize`（b12110）轉成。官方 repo 只提供 Q8_0，所以 Q4 是本地轉出的版本；轉換時有 192 個張量退回為其他量化型別，品質低於從 F16 轉出。另有 `packages\llamacpp-cpu-win-x64-b12110.zip`（後端套件，53 個檔案，由 `llm-local package-backend` 產生）。
- `metainfo\`：三個 `<infohash>.metainfo`（Q8、Q4、後端套件），piece 長度 1 MiB。Q8 的 infohash 與 v1 目錄相同（`f1f17430…`）。
- `..\start-smoke-v2.ps1`：與 `start-smoke.ps1` 相同的埠與路徑，只改 LLM host 的設定。語法檢查通過，尚未執行。

獨立驗證（`llm-local run`，不經過 Nodepool 與 Worker）：

- Q4_K_M，RAM 4 GB：回答正確，`context_per_slot` 為 8192，`quantization` 為 Q4_K_M；llama-server 以 `--cache-type-k/-v q8_0 --flash-attn on` 啟動成功。
- 同一個模型，RAM 預算 600 MB：Q8_0 放不下（需 433 MiB，可用 344 MiB，拒絕載入）；Q4_K_M 的視窗為 1,057 token。視窗由記憶體決定，而且在小記憶體上 Q4 能保留較長的視窗。

仍需取得同意的操作：

- 把 v2 目錄發布到執行中的 Nodepool（`PublishModelCatalog` RPC，需要管理員權杖；Nodepool 以 `LLM_CATALOG_PUBLIC_KEY_FILE` 驗簽）。目前 Nodepool 只有 v1 目錄。Q8 的 infohash 沒變，追蹤器的允許清單已涵蓋 Q8；Q4 與後端套件要發布後才會被追蹤。
- 停止現行 smoke 的 Nodepool、Master、Worker，改用 `start-smoke-v2.ps1` 啟動。這會中斷執行中的服務。
- `hivemind-bin.exe` 需以目前的程式碼重新建置。執行中的舊 exe 不能被覆寫（Windows 會鎖定），需要先把它改名保留；這一步尚未做。

## 13.5 編譯與測試結果（2026-12-12，Linux）

- 工具鏈對齊 CI：hivemind-rs 用 Rust 1.98.1，executor-rs 用 Rust 1.90.0；前端用 Node 20。
- hivemind-rs 全 workspace：`cargo test --workspace --all-targets --locked` 1504 通過、0 失敗、2 忽略，帶 PostgreSQL 18（`HIVEMIND_REQUIRE_TEST_DATABASE=1`）。`cargo fmt --check` 與 `cargo clippy --workspace --all-targets --locked -- -D warnings` 通過。
- executor-rs：430 通過；fmt 與 `clippy --all-features -D warnings` 通過。
- 前端：master-ui 130、worker-ui 107、bff 69、官網 111、desktop 契約 10 通過；master-ui、worker-ui、官網的生產 build 皆成功。
- 官網 Turbopack build 先前的失敗（找不到 `lightningcss.linux-x64-gnu.node`）原因是 `.next/` 內殘留的失敗快取；清除後 Turbopack build 成功。
- 仍未涵蓋：端到端 smoke（第 13.3 節）、非 CPU 後端、Windows AppContainer 的實機整合測試（見 WINDOWS_LLM_SANDBOX 文件）、PowerShell 打包測試（本機沒有 PowerShell）。

## 13.6 2026-12-12（Linux）：獨立推理、Vulkan 可行性、S1 部分量測

**狀態更正**：§6 與 §9 的程式碼已存在於 `crates/llm-verifier`（`receipts.rs` 簽章收據與帳本、`teacher_forcing.rs` 驗證（已由 13.9 的 `answer_check.rs` 取代）、`reputation.rs`、`economics.rs` 防女巫），commit `fb2a926f`，各自有單元測試。但目前只有函式庫與其測試，**尚未接到 Nodepool、proto 或結算路徑**（已確認 `node-manager` 只使用 reputation）。因此「未實作」應改為「函式庫已有、未接線」。仍未驗證的是門檻本身（下方 S1）。

### 獨立推理（對應 13.4 的 `llm-local run`，Linux）

- 模型 `qwen2.5-0.5b-instruct-q4_k_m`（Apache-2.0，491,400,032 bytes）、後端套件 `llamacpp-cpu-linux-x64`，engine b12110，`--isolation unsafe-dev-host`（僅開發用）。
- 流程：`keygen` → `package-backend` → `make-metainfo`（模型 infohash `a0d8fcf9…`，後端 `b07e06ce…`）→ 手寫 v2 目錄 → `sign-catalog` / `verify-catalog`（通過）→ `seed` 於 127.0.0.1 → `fetch`（469 piece，0 rejected，約 28 MiB/s）→ `run`。
- 結果：回答 "France's capital is Paris."，`stop_type` = eos，`quantization` = Q4_K_M 與表頭一致。
- 未涵蓋：Nodepool、Worker、Master 聊天頁的端到端；`seed` 只能對模型做種，後端套件的 swarm 分發路徑未測（`run` 直接使用本機 `--module` 與 `--engine`）。

### 加速器可行性（Intel UHD 630 iGPU，Vulkan）

- 使用 b12110 的 `ubuntu-vulkan-x64` 預編譯版，`-ngl 99`，回答正確，層配置到 `Vulkan0`。
- 日誌警告：flash attention 的 K/V 列被配置到 CPU（"usually due to missing support"），以 iGPU 做效能判斷前需要先處理。
- 這只證明硬體路徑可行，**尚未實作 Vulkan 後端模組**（catalog 條目、套件、裝置探測與准入）。

### S1 部分量測（§9）

腳本：`scripts/llm_s1_teacher_forcing.py`；證據：`docs/evidence/llm-s1-cpu-vs-vulkan-2026-12-12.json`。

- 參考節點：CPU（`-ngl 0`）；候選：Vulkan iGPU（`-ngl 99`）與 CPU 自身。6 個提示、各 16 個 token，共 96 個位置，Q4_K_M，溫度 0，逐位置 teacher forcing（top-10）。

| 比較 | 平均 \|Δlogprob\| | 最大 | top-k 命中 | argmax 一致 | 門檻 |
|---|---|---|---|---|---|
| CPU vs CPU（同硬體） | 0.0155 | 0.0975 | 100% | 98.96% | strict：通過 |
| Vulkan iGPU vs CPU | 0.0254 | 0.2306 | 100% | 97.92% | cross_hardware_quantized：通過 |

- **重要發現**：同硬體也不是逐位元相同。參考端以 prefill 重算，與候選端逐 token decode 的數值路徑不同，近似平手的 token 會翻轉。因此 §9 的門檻不能以「完全一致」為標準，必須以噪音基線為參照。
- 限制：一個模型、一個量化、6 個提示、96 個 token。**不足以回答** Q4_K_M 與 Q8_0 是否可區分、誤判率、溫度大於 0 的門檻，這些仍是 S1 的未完成部分。
- 驗證判定由腳本依 `VerificationPolicy` 的兩組門檻重算，未直接呼叫 Rust 函式。

### 仍未完成

- 第 6、9 節接線到 Nodepool 與結算；收據與驗證的重新設計（需要營運者決定第 10 節第 8、9、10 項）。
- S1 的 Q4/Q8、溫度、誤判率與更多硬體組合。
- Vulkan 後端模組與 flash attention 的 CPU 回退問題。

## 13.7 Vulkan 後端模組（2026-12-12，Linux）

- **結構**：`hivemind-llm-backend-llamacpp-core`（共用邏輯，rlib）；`hivemind-llm-backend-llamacpp`（CPU，cdylib）；`hivemind-llm-backend-llamacpp-vulkan`（Vulkan，cdylib，匯出 `hivemind_llm_backend_llamacpp_vulkan.so`）。兩個 library 各自只匯出一組 ABI 符號，避免共用 rlib 造成的符號衝突（已驗證兩者各匯出 8 個 `hm_llm_backend_*` 符號）。
- **後端與裝置**：backend id `llamacpp-vulkan`，裝置類別 `intel_gpu`，裝置 id `gpu0`。catalog 只列 `intel_gpu`，因為目前只在 Intel 內顯上驗證過；NVIDIA 與 AMD 的 Vulkan 要有硬體驗證後再加入（符合 `DeviceClass` 的「新增類別需經驗證」原則）。
- **記憶體與 offload**：ABI `LoadRequest` 新增可選欄位 `memory_budget`（`#[serde(default)]`，舊 host 與舊模組互相相容，已加測試）。host 以 `model_budget` 算出的值傳給模組，模組以 `GpuOffloadPolicy::Auto` 搭配該預算，讓 runtime 的 `compute_safe_offload_plan` 決定 `-ngl`。沒有 VRAM 預算時拒絕載入，不會悄悄退回 CPU。
- **Worker 偵測**：Linux 上從 sysfs 讀取 PCI `0000:00:02.0`（Intel 內顯的慣例位址）的 vendor 與 class，列為 `intel_gpu`，記憶體取系統 RAM（統一記憶體）。獨立 Intel 顯卡不會被列出，因為它的專屬記憶體尚未讀取。Windows 尚未偵測 Intel GPU。
- **llm-local**：`run` 新增 `--device`、`--ram-budget-mb`、`--vram-budget-mb`，輸出新增 `gpu_layers`。

### 驗證（Intel UHD 630，llama.cpp b12110 Vulkan 版）

| 情境 | 結果 |
|---|---|
| VRAM 預算 1000 MB | 回答 "France's capital is Paris."，`gpu_layers` 24（全部 24 層） |
| VRAM 預算 700 MB | `gpu_layers` 20，預算減少時 offload 層數跟著減少 |
| VRAM 預算 0 | 拒絕載入，`insufficient_memory` |
| 把 `gpu0` 指定給 CPU 模組 | 拒絕載入，`invalid_request` |
| CPU 模組 `real_server` 整合測試（回歸） | 2/2 通過 |

- 單元測試：ABI 9、核心 10（含 Vulkan 的 describe、probe、拒絕條件）、llm-host 57（含 Intel 內顯選擇與「沒有 Intel GPU 的主機不會拿到 Vulkan 後端」）、runtime 54、hivemind-bin 的 Worker 偵測 5（需 `worker` feature）。
- `clippy -D warnings` 通過（改動的 crates，all-targets）。
- 簽章 catalog（generation 2）同時含 `llamacpp-cpu` 與 `llamacpp-vulkan`，`verify-catalog` 通過。

### 未驗證

- **Worker 端到端**：未以 `hivemind-bin` 啟動真正的 Worker，讓它偵測內顯、接收 Nodepool 派發並透過 host 選擇後端。目前只有函式層級的測試與獨立的 `llm-local run`。
- **效能**：未量測 tokens/s，也未比較 CPU 與 iGPU 的速度。
- **flash attention**：日誌顯示 flash attention 的 K/V 列配置到 CPU（"usually due to missing support"），模型層仍在 Vulkan。這影響速度，不影響結果正確性，需另外處理。
- **統一記憶體的計算**：iGPU 的預算取系統 RAM，與 CPU 模型共用同一塊記憶體。host 的 `committed_bytes` 會扣除已載入模型的用量，但尚未對 iGPU 與 CPU 的重疊做專門處理。
- **Windows Vulkan 套件**與 Windows 上的 Intel 偵測：未做。
- **獨立 Intel、NVIDIA、AMD 顯卡**：未驗證，故未列入 catalog。


### 13.8 同機端到端：Vulkan（2026-12-12，Linux）

- 環境：獨立的本機 Nodepool（PostgreSQL 18、Redis 7 暫時容器，埠 50151）、Worker（埠 50153，`LLM_HOST_GPU=auto`，`LLM_HOST_BACKEND=auto`，`LLM_HOST_ISOLATION=unsafe-dev-host`）。不是線上服務；目錄第 3 代只發布到這個本機 Nodepool。
- 流程：`llm-host publish-catalog` 發布已簽章目錄 → Worker 載入 `llamacpp-vulkan` → `llm-host chat` 經 Nodepool 送出問題，回答 "Paris"。
- 證據：執行中的 llama-server 來自 `llamacpp-vulkan` 安裝目錄，參數含 `-ngl 24`（24 層上 Vulkan）。
- 這次發現並修正兩個 bug：
  1. `llm-local package-backend` 略過所有符號連結，`libllama.so.0` 等 soname 連結沒有進入套件，llama-server 無法啟動（c6ce1849）。
  2. 安裝套件時 llama-server 沒有執行權限，host 報 `Permission denied`（2f31c3a9）。
- 未涵蓋或限制：
  - 隔離採用 `unsafe-dev-host`。沒有驗證 Linux 上 `required` 的行為。
  - 後端套件的 metainfo 沒有依新的套件雜湊重新產生，所以此 Worker 無法把後端套件提供給其他節點（啟動日誌有警告）。
  - 沒有經過 Master 聊天頁，也沒有測量 tokens/s。
  - 沒有驗證 Q4/Q8 的選擇與 §9 驗證。

### 13.9 回答檢查：量測與實作（2026-12-25，Linux CPU）

問題：參考節點只看提示與回答，能不能看出 Worker 用了比目錄所列更便宜的版本？Worker 自報的機率一概不用。

- 腳本：`scripts/llm_answer_check_calibration.py`；證據：`docs/evidence/llm-answer-check-qwen3-0.6b-2026-12-25.json`。
- 目錄版本 Qwen3-0.6B Q8_0；對照為同模型的 Q4_K_M 與 Q2_K。24 個提示、每個回答 64 個 token，取樣設定與 Worker 實際使用的相同（引擎預設的 top-k 40、min-p 0.05）。
- 指標「超額差距」：參考節點眼中最可能的 token 與實際 token 的對數機率差，扣掉同樣取樣設定下本來就會有的平均差距。誠實的回答應接近 0。

| 回答來自 | 溫度 0：平均（範圍） | 溫度 0.7：平均（範圍） | 溫度 1：平均（範圍） |
|---|---|---|---|
| Q8_0（誠實） | 0.000（0.000–0.000） | 0.000（−0.063–0.098） | −0.028（−0.144–0.155） |
| Q4_K_M | 0.086（0.009–0.257） | 0.091（0.004–0.256） | 0.108（−0.058–0.210） |
| Q2_K | 1.342（0.556–2.067） | 1.509（0.276–2.537） | 1.276（0.648–2.399） |

判定：

- 單一回答超過 0.3 標為可疑。72 個誠實回答與 72 個 Q4_K_M 回答都在門檻以下；71 個 Q2_K 回答只有 1 個沒被抓到。
- Q4_K_M 冒充 Q8_0 無法靠單一回答分辨。同一台 Worker 累積 20 個以上回答、平均超過 0.05，且參考節點用同一版本時，才標示「可能是更便宜的版本」。
- 陷入重複迴圈的回答，後段連參考模型也猜得到，差距會被稀釋。所以一半的 token 固定取自開頭，另一半的位置隨機。

實作（`node-manager/src/llm_control/answer_checks.rs`）：

- 預設關閉。設定 `HIVEMIND_LLM_CHECK_RATE_BPS` 與 `HIVEMIND_LLM_CHECK_VERIFIERS` 後，Nodepool 從「由其他帳號服務」的請求中抽樣，交給營運者指定的 Worker 計分；使用自己裝置的請求不會被抽。
- 評分對象是 Nodepool 自己轉送過的文字。提示與回答只暫存在記憶體，不寫入資料庫。
- 只記錄結果，不影響結算、信譽或餘額；費用由營運者負擔。`hivemind spot-check answers` 可查詢，也會列出文字實際的 token 數與 Worker 申報的數量。
- 驗證 Worker 的後端套件要含 `hm_llm_backend_score`；舊套件仍可正常推理，但不能擔任驗證者。

限制：只量過一個模型、一種 CPU，參考與候選用同一個引擎。跨硬體的雜訊見 13.6，會讓溫度 0 的誠實回答不再是 0。冒充者若使用品質接近的模型，單一回答可能通過。

## 13.10 2026-12-25：上傳優先（第 6 節）

- 下載端完成後，把每個來源送出、且通過雜湊檢查的位元組數回報給 Nodepool（`ModelSwarmTrackerService.ReportModelDownload`）。回報走已登入的連線，所以不需要另外簽名，先前未接線的 `receipts.rs` 已刪除。
- Nodepool 只承認目前宣告持有該檔的 Worker，不計同帳號的下載。每個下載帳號對每個檔案，30 天內最多計一份檔案的大小。
- 上傳量只影響排序：滿分等於 10 ms 的往返時間。30 天內上傳 32 GiB 得滿分，單一下載帳號最多算 8 GiB。不發 CPT。
- 回報仍是下載端的宣告。用多個帳號互相回報可以騙到這個小幅優先，但騙不到錢，也贏不過明顯較快的 Worker。
- 同時補上的檢查：Worker 宣告的做種位址必須在它註冊的機器上，否則拒絕。先前可以宣告別人的位址。
