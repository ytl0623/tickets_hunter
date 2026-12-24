# Tickets Hunter — Rust 核心重寫（Phase 1）

本目錄包含 Tickets Hunter 的 Rust 重寫實作，保留原本 [src/](../src) 的 Python 版本以便並排驗證與效能比較。

## 模組架構（依循 `docs/02-development/code-boundaries.md` 單向依賴）

```text
bin/tickets_hunter.rs    --> platforms/*, cdp_common, settings, util
bin/settings_server.rs   --> settings, util
platforms/tixcraft.rs    --> cdp_common, ocr_client, util
cdp_common.rs            --> util, settings, chrome_downloader
ocr_client.rs            --> util（內嵌 ocr_worker.py）
settings.rs              --> util
chrome_downloader.rs     --> (無專案內部依賴)
util.rs                  --> (無專案內部依賴)
```

### Phase 1 已完成項目

| 模組 | 對應 Python 檔案 | 說明 |
|------|------------------|------|
| `src/util.rs` | `src/util.py` | 關鍵字比對（OR／AND／分號）、排除關鍵字、HTML 去除、全半形與中文數字正規化、選擇模式、刷新間隔、`DebugLogger`、Discord／Telegram 通知 |
| `src/settings.rs` + `src/bin/settings_server.rs` | `src/settings.py` | 完整設定綱要與遷移邏輯、多實例 Profile CRUD、心跳狀態與 Axum 設定 Web Server（直接服務 `src/www/`） |
| `src/chrome_downloader.rs` | `src/chrome_downloader.py` | 系統 Chrome 偵測與 Chrome for Testing 下載解壓（保留 Unix 權限與符號連結） |
| `src/cdp_common.rs` | `src/nodriver_common.py` | 原生 WebSocket CDP 引擎（`tokio-tungstenite`）、逾時安全（不會因逾時造成 listener 中斷）、Chrome 生命週期管理、DOM／Checkbox／URL 輪詢與暫停／停止旗標 |
| `src/platforms/tixcraft.rs` | `src/platforms/tixcraft.py` | TixCraft 已移植的流程（Stage 3 詳細頁導向 → Stage 4 日期選擇 → Stage 5 區域選擇 → Stage 6／7／9／10 票數設定、條款勾選與 ddddocr 驗證碼自動辨識輸入 → Stage 11 結帳偵測與通知） |
| `src/ocr_client.rs` + `ocr_worker.py` | `src/nodriver_common.py` 的 OCR 模型建立邏輯 | 常駐 Python ddddocr 子行程（開機背景預載模型、JSON-lines 通訊、設定變更自動重啟）；找不到可用的 Python／ddddocr 時自動退回手動輸入 |
| `src/bin/tickets_hunter.rs` | `src/nodriver_tixcraft.py` | CLI 參數解析、設定熱重載、`refresh_datetime` 倒數閘門、背景心跳寫入與 URL 路由 |

> **安全與倫理邊界**：
> - 僅針對 TixCraft 自有的圖片驗證碼以本機 ONNX 模型自動辨識；無法辨識或環境未安裝 Python／ddddocr 時退回聚焦輸入框並交由使用者手動完成。不繞過 Cloudflare／反機器人挑戰。
> - 不實作自動付款；偵測到結帳頁面僅發送通知，由使用者手動完成付款。

## 建置與執行

```bash
cd rust
cargo test
cargo build --release

# 啟動設定介面 Web Server（預設監聽 127.0.0.1:16888，服務 ../src/www）
./target/release/tickets-hunter-settings

# 啟動主自動化程式
./target/release/tickets-hunter --input /path/to/config.json --headless true
```

### 執行階段與圖片設定

Windows 可在專案根目錄執行 `.\start.cmd`。進入「執行階段」後，可在實例清單按「停止」，或先在「執行狀態」選取單一存活實例再按「停止」。確認後該實例會結束，並關閉由它啟動的瀏覽器。若使用 `--mcp-connect` 連接外部 Chrome，Rust 只會中斷連線。「全部存活實例」不提供批次停止。

「進階設定」的「隱藏部份圖片」會依 `test` 的網址規則封鎖活動海報、部分字型與圖示。儲存後，新請求會套用更新的規則。已經顯示的圖片會留在頁面上，重新整理後才會重新載入。一般 JPG、座位圖與驗證碼不會因副檔名而一律遭到封鎖。

從專案根目錄執行 `python rust/benchmarks/check_runtime.py` 可測試發行版。測試使用暫存目錄、本機 HTTP 伺服器及獨立 Chrome，涵蓋圖片設定切換、重複啟動、指定實例暫停與停止、心跳清理、設定檔排程及無效名稱。需先安裝 Chrome 並建置兩個 Rust 執行檔。

### 與 test 分支的差異

比對基準為 `test` 的 `72e04ffa`。兩邊預設設定的 89 個末端欄位名稱相符，部分設定在 Rust 仍未生效。

| 範圍 | Rust 狀態 |
|---|---|
| 設定介面與實例控制 | 已修正 Windows 啟動路徑、設定目錄傳遞、舊暫停與停止旗標、心跳清理，以及設定檔的定時暫停與繼續。額外編號的分身不跟隨原設定檔排程。 |
| 圖片與網路 | 已對照圖片與 Facebook 開關的規則。Python 另外維護的通用追蹤服務封鎖清單尚未完整移植。 |
| TixCraft | 已有場次、區域、票數、圖片驗證碼、條款、結帳頁偵測等主要流程。會員或問答驗證頁、NonBrowser 圖片來源、音效提示與部分錯誤處理尚未對齊。 |
| Ticketmaster | 已有部分共用路由，缺少專屬場次、票區、票價及促銷代碼流程。 |
| 其他平台 | 尚未移植 Python 的 KKTIX、ibon、寬宏、TicketPlus、FamiTicket、Cityline、HKTicketing、FANSI GO、FunOne、Melon、Facebook 模組。 |
| 外部通知 | 已有 Discord 和 Telegram 通知程式碼，離線測試未向外部傳送訊息。 |

### 驗證碼自動辨識執行需求

- 需要可用的 Python 3 與 `ddddocr`（`pip install -r requirement.txt`）。程式會依序尋找環境變數 `TICKETS_HUNTER_PYTHON`、應用程式目錄或其上層的 `.venv`／`venv`、系統 `python3`／`python`。
- 模型沿用 `src/assets/model/tixcraft_tm` 與 `src/assets/model/universal`，並在啟動時於背景預載，預載完成前的首次辨識仍可能需要等待。
- 內附的 TixCraft 與通用模型使用 ONNX Runtime 直接讀取字元索引，圖片前處理沿用 ddddocr 1.5.6 的規則。模型無法載入時會嘗試替代模型，辨識服務無法啟動時改由使用者手動輸入。
- 自動送出關閉時，填入後請先核對答案。手動修改或清空欄位後，同一張圖片不會重複填入。圖片來源在辨識期間改變時會捨棄舊答案。

從 `rust/` 執行 `cargo test --release --lib offline_captcha -- --ignored --nocapture` 可在本機 Chrome 的空白頁驗證擷取、辨識與填入。測試使用通用模型與合成文字，排除第一輪後統計 10 次耗時，不連線售票網站。

## 執行時間比較（Python `zendriver` vs Rust 原生 CDP）

使用本機模擬 TixCraft 多頁售票網站（`http://tixcraft.com.localhost:<port>/...`，30 個場次列、120 個票區、無驗證碼送出表單至 `/ticket/checkout`，全程不連線真實售票網站），各跑 5 輪交替實測（Chrome 158 `--headless=new`）：

```bash
python3 rust/benchmarks/bench_cdp_e2e.py --runs 5
```

| 指標 | Python (`zendriver`) Mean (Median) | Rust (原生 CDP) Mean (Median) | 加速倍數（Mean / Median） |
|------|-----------------------------------:|------------------------------:|-------------------------:|
| **端對端總耗時（啟動 → 結帳頁）** | 3749.3 ms (3701.3 ms) | 1273.9 ms (740.7 ms) | **2.94x / 5.00x** |
| **冷啟動 + Chrome CDP 連線 → 活動頁** | 1923.3 ms (1587.9 ms) | 1078.6 ms (565.1 ms) | **1.78x / 2.81x** |
| **完整網頁流程（活動頁 → 結帳頁）** | 1826.0 ms (1772.0 ms) | 195.3 ms (202.4 ms) | **9.35x / 8.75x** |
| **純主動 CDP 階段 4→11（場次頁 → 結帳頁）** | 125.1 ms (124.6 ms) | 114.9 ms (110.1 ms) | **1.09x / 1.13x** |
| 　Stage 3→4（活動詳細頁 → 場次頁）* | 1700.9 ms (1626.3 ms) | 80.4 ms (75.0 ms) | 21.14x / 21.68x |
| 　Stage 4→5（場次頁 → 區域頁，30 場次） | 37.3 ms (39.7 ms) | 35.9 ms (33.7 ms) | 1.04x / 1.18x |
| 　Stage 5→6（區域頁 → 票數頁，120 票區） | 43.0 ms (39.7 ms) | 39.1 ms (37.6 ms) | 1.10x / 1.06x |
| 　Stage 6→11（票數頁 → 結帳頁） | 44.9 ms (47.2 ms) | 39.9 ms (38.4 ms) | 1.12x / 1.23x |
| **Bot 行程峰值記憶體（Peak RSS）** | **52.9 MB** | **6.8 MB** | **記憶體減少 7.78x** |

\* 說明：Python 原版在 `src/nodriver_tixcraft.py` 的 `nodriver_goto_homepage()` 開啟首頁後固定有一段 `asyncio.sleep(random.uniform(1.0, 2.5))`（約 1.6 秒），因此完整流程與 Stage 3→4 差距最大；在完全沒有人為等待的 **Stage 4→11** 階段，約 85–90% 的耗時來自 Chrome 本身的頁面導覽、HTML 解析與 V8 執行，Rust 仍比 Python 節省約 9–13% 時間，且冷啟動中位數快 2.81 倍、單實例記憶體佔用降低 7.78 倍。
