# Windows 原生沙箱（AppContainer）— 2026-12-02

## 目的

公開網路承接推理時，`llama-server` 會處理其他使用者送來的 prompt，而且引擎是 C/C++ 原生程式碼。Linux rootless OCI 在 Windows 上不能執行，所以 Windows Worker 需要自己的隔離。本文件記錄以 Windows AppContainer 為基礎的方案、探針結果與目前狀態。這是獨立的 Windows 政策，不是 Linux OCI 政策的套用。

## 探針結果（2026-12-02，不需系統管理員權限）

探針腳本在 `E:\hivemind-coord\out\agent-claude\sandbox-spike\`，不屬於產品程式碼。

| 項目 | 結果 |
|---|---|
| 建立 AppContainer 設定檔，以 `SECURITY_CAPABILITIES` 啟動子行程 | 可行 |
| 讀取授權檔案、寫入授權資料夾，其他位置 | 符合預期：授權內允許，其他 `EPERM` |
| 祖先資料夾需要授權嗎 | 不需要。C: 上父層都沒有該 SID 的 ACE 時，授權檔案仍可讀取 |
| 容器外的 loopback 連入容器 | 被擋（curl 結束碼 28） |
| 同一容器內兩個行程的 loopback | 可通 |
| 容器連到容器外的 loopback 服務 | 被擋（`ETIMEDOUT`）。引擎碰不到 Worker 的本機服務 |
| 容器連外網（1.1.1.1:443） | 被擋（`EACCES`） |
| 容器內建立具名管線伺服器 | 失敗（`EADDRINUSE`） |
| 容器外建立具名管線（授權容器 SID 的 ReadWrite），容器內當客戶端連線 | 可通，HTTP 往返成功 |
| 只含 `SystemRoot`、`PATH`、`TEMP`、`TMP` 的最小環境區塊 | 啟動失敗（`ERROR_ENVVAR_NOT_FOUND`，203）。完整環境可啟動。原因未明 |
| `PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY` | 失敗（`ERROR_BAD_LENGTH`，24）。改用 Job Object 的行程數上限 |
| 寫入磁碟根目錄的 ACL | 逾時。`icacls`、`Set-Acl` 與直接呼叫 Win32 API 都卡住 |

`E:\` 根目錄上還留著探針 SID 的 `(X,RA)` ACE，需要在機器閒置時移除（見「待辦」第 7 項）。產品程式碼不再寫入任何磁碟根目錄的 ACL。

## 設計

- **容器內**：`llama-server`（監聽 `127.0.0.1:<port>`）與 `llm-sandbox-bridge.exe`。兩者在同一個 AppContainer 中，互相的 loopback 可通。
- **Worker 與橋接程序**：兩條匿名管線（stdin、stdout，以 handle 繼承傳入），在上面跑 `mux` 協定。`mux` 讓多條 TCP 連線共用一條位元組串流。容器外的任何程序都無法直接連到容器內的伺服器。
- **Worker 端**：本機 loopback proxy（`127.0.0.1:0`）。`reqwest` 的程式不變，base URL 指向 proxy。
- **權限**：容器 SID 不帶任何 capability，因此沒有網路。授權只包含 runtime 資料夾（讀取與執行）、模型檔（讀取）與 scratch 資料夾（修改）。
- **Job Object**：`KILL_ON_JOB_CLOSE`、總記憶體上限（預設 `max(16 GiB, 模型大小 × 3)`，是安全網，實際視窗仍由記憶體規劃決定）、`ActiveProcessLimit = 2`、UI 限制全開。
- **行程緩解政策**（數值來自 SDK 的 `WinBase.h`）：`WIN32K_SYSTEM_CALL_DISABLE`（1<<28）、`EXTENSION_POINT_DISABLE`（1<<32）、`PROHIBIT_DYNAMIC_CODE`（1<<36）、`IMAGE_LOAD_NO_REMOTE`（1<<52）、`IMAGE_LOAD_NO_LOW_LABEL`（1<<56）。不啟用 `BLOCK_NON_MICROSOFT_BINARIES`，因為它會擋掉未簽章的 llama DLL。
- **環境變數**：只傳 `SystemRoot`、`PATH`（runtime 資料夾與 System32）、`TEMP`、`TMP`。Worker 自己的環境變數不傳給引擎。
- **失敗關閉**：橋接程序不存在、設定檔或授權建立失敗，都回報 `IsolationUnavailable`，不退回直接執行。

## 實作狀態（2026-12-02）

以下已寫入工作樹。**編譯、單元測試與 clippy 已通過**（見下）；**端到端的 AppContainer 實機測試尚未執行**。

編譯與測試（2026-12-02，單一 job、每次一個 crate、`--locked`，看門狗底線 3 GB）：
- `check -p hivemind-llm-runtime --tests`：通過，無警告。第一次嘗試於 2.91 GB 被停止（windows-sys 重新檢查的峰值），Zed 沒有受影響。第二次開始時可用 5.54 GB，在 `llm-sandbox-bridge` 的測試目標處失敗（未使用的 import，與測試 helper 缺少生命週期標註），修正後通過。這次最低可用 3.78 GB：分頁檔從 4 GB 擴大到約 6.2 GB，看門狗沒有觸發。
- `test -p hivemind-llm-runtime --lib`：58 通過，0 失敗。`--bins`：3 通過（bridge 的 `the_port_is_read_and_checked`，以及 `llm-local` 的 2 個測試）。
- `test -p hivemind-llm-backend-llamacpp --lib`：6 通過。
- `test -p hivemind-llm-host --lib --bins`：55 通過。
- `rustfmt --check`：修改過的檔案皆通過。
- `clippy --all-targets --locked -- -D warnings`：`llm-runtime`、`llm-backend-llamacpp`、`llm-host` 三個 crate 皆通過，無警告。第一次嘗試因可用量 4.8 GB 低於啟動門檻而跳過；之後在 7 GB 時執行。
- `Cargo.lock` 在 `--locked` 下未被改動。

靜態核對：`sandbox_windows.rs` 使用的 windows-sys 0.61.2 函式、常數與結構欄位，已逐一對照 SDK 綁定原始碼。編譯與測試前後修正的問題：`apply` 的 `fold` 型別明確化；移除未使用的 `close` 與 `JOBOBJECTINFOCLASS` import；`mux::pump` 本地寫入失敗時改為送出 RESET 給對端，避免對端的 llama-server 連線保持開啟、繼續生成沒有人讀取的回應；`llm-sandbox-bridge.rs` 測試 helper 的生命週期標註。

- `crates/llm-runtime/src/mux.rs`：跨平台的多工層。測試用記憶體內的 duplex 串流，涵蓋雙向傳輸、多條連線同時進行、目標未監聽時回 RESET，以及本地寫入失敗時回 RESET（`a_local_write_failure_resets_the_channel_on_the_peer`）。暫時停用 RESET 那一行後，該測試確實失敗（「對端不知道通道已被重置」），還原後通過。
- `crates/llm-runtime/src/bin/llm-sandbox-bridge.rs`：容器內的橋接程序，只連到 `127.0.0.1:<port>`。
- `crates/llm-runtime/src/sandbox_windows.rs`（僅 Windows）：AppContainer 設定檔、授權（以引用計數管理，離開時撤銷）、Job Object、匿名管線、以 suspended 方式啟動並綁定 Job、緩解政策、環境區塊與命令列引號規則。
- `crates/llm-runtime/src/server.rs`：`start` 在 `ExecutionBackend::WindowsAppContainer` 時走 `start_in_appcontainer`。就緒檢查與關閉流程加上沙箱分支。金鑰檔可建立在指定資料夾中（`ApiKeyFile::create_in`）。
- `crates/llm-runtime/src/isolation.rs`：`require_backend` 回傳 `ExecutionBackend`（`Host`、`Oci`、`WindowsAppContainer`）。
- `crates/llm-backend-llamacpp/src/lib.rs`：接受 `required` 與 `unsafe-dev-host`，其他值回 `INVALID_REQUEST`。
- `crates/llm-host/src/config.rs`：Windows 上接受 `LLM_HOST_ISOLATION=required`。其他平台拒絕，並說明沒有 Linux 沙箱接到這個設定。

## 公開承接前必須完成的閘門

1. **編譯、單元測試與 clippy**：已通過（見上）。
2. **整合測試**：真實 `llama-server` 在容器內載入 Q4 模型，經 proxy 的 `/health` 與 `/completion` 有回應。另外驗證：容器內讀取未授權檔案失敗、外連失敗、寫入未授權資料夾失敗、容器外的 loopback 無法連入。
3. **PROHIBIT_DYNAMIC_CODE**：確認不影響 llama.cpp 的 CPU 後端。若影響，移除該位元並更新本文件。
4. **最小環境區塊**：找出 `ERROR_ENVVAR_NOT_FOUND`（203）的原因，確認最小環境能啟動。
5. **打包與簽章**：`llm-sandbox-bridge.exe` 必須與 `llama-server.exe` 放在同一個 runtime 資料夾。後端套件 zip 與 runtime manifest 要重新產生。套件 SHA 改變後，catalog 要以新 generation 重新簽署發布（v2 的套件 SHA 會失效）。
6. **端到端 smoke**：Worker 以 `LLM_HOST_ISOLATION=required` 承接，Worker 頁面顯示模型載入，`llm-host chat` 得到回答。
7. **清理探針殘留**：
   - 移除 `E:\` 根目錄上探針 SID 的 ACE。在機器閒置時，從系統管理員的 shell 執行 `icacls E:\ /remove *S-1-15-2-3668073666-3236917947-4100019687-1253653893-147068521-1846157230-1134229194`，或重新開機後再做。
   - 刪除 AppContainer 設定檔 `hivemind.spike.probe`。
   - 刪除 `C:\hivemind-sandbox-test`。
8. **產品政策**：由產品負責人確認 Windows 沙箱政策的表述，並決定何時開放公開承接。

## 已知限制

- AppContainer 是 Windows 的安全邊界，不是虛擬機。核心或 win32k 的漏洞仍可能讓程序逃逸。沙箱的目標是限縮漏洞被利用後的後果，不是保證沒有漏洞。
- 沙箱不保證回答內容正確。被攻破的引擎仍可回傳錯誤內容，這屬於結果完整性的問題，不在本方案範圍內。
- 目前只有 CPU 後端。GPU 後端在沙箱內的行為尚未驗證。
- Linux 的 rootless OCI 路徑（`RequiredOci`）沒有改動，也沒有接到 `LLM_HOST_ISOLATION`。
