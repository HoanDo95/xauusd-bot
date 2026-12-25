# Exness Trading API Exporter (read-only)

Thay thế MT5 terminal + `scripts/local-mt5/exness_exporter.py` bằng **Exness Trading API chính thức** (scope Trading → Read-only), không đặt lệnh, không lưu mật khẩu MT5.

## Dữ liệu ghi ra

Giữ nguyên contract feed cũ để backend Rust không cần sửa:

- `<out>/xauusd_bars.json` — `symbol`, `server`, `updated_at` (UTC `YYYY.MM.DD HH:MM:SS`), `tick {bid, ask, time}`, `timeframes { M15, H1, H4, D1 }` mỗi TF 500 nến đã đóng `{t,o,h,l,c,v}`.
- `<out>/xauusd_m1.json` — `symbol`, `server`, `updated_at`, `bars` 1000 nến M1 đã đóng.

Mặc định `<out> = C:\mt5-jason\MQL5\Files` (đúng path backend đang đọc qua `EXNESS_BARS_PATH=/mnt/c/mt5-jason/MQL5/Files/xauusd_bars.json`).

## Credentials

File ngoài repo, chỉ user Windows hiện tại đọc được (ACL user-only):

```
%USERPROFILE%\.exness\api.env
```

Các biến:

```env
EXN_API_KEY=exnsk-...
EXN_PRIVATE_KEY=<128 hex Ed25519 private key>   # hoặc EXN_PRIVATE_KEY_FILE=...\private.pem
EXN_ACCOUNT_ID=28000184816
EXN_DISCOVERY_BASE_URL=api.exness.com           # tự thêm https:// nếu thiếu scheme
# EXN_INSTRUMENT=XAUUSD
```

Không commit file này, không dán key vào chat/log. Access Point được cache tại `%USERPROFILE%\.exness\access_point_<account>.json` (có thể override bằng `EXNESS_API_CACHE_DIR`).

## Cài đặt & chạy

```powershell
cd gold-signal-bot\scripts\local-exness-api
npm install --no-audit --no-fund

# Test một lần, ghi ra thư mục staging (không đụng feed live):
node exness_api_exporter.mjs --once --out-dir="C:\temp\xauusd-staging"

# Chạy nền (start-bot.ps1 tự làm việc này):
node exness_api_exporter.mjs
```

Biến môi trường tuỳ chọn: `EXNESS_API_ENV_FILE`, `EXNESS_API_OUT_DIR`, `EXNESS_API_REFRESH_SECS` (mặc định 10), `EXNESS_API_M1_EVERY_SECS` (mặc định 60), `EXNESS_API_SYMBOL` (mặc định `XAUUSD`).

## Cách hoạt động

- **Candles (REST)**: mỗi TF gọi `GET /v1/market-data/accounts/{id}/candles?instrument=XAUUSD&price_type=bid&timeframe=...&from=<open nến đóng gần nhất>&count=-N`. `count` âm lấy nến lùi về trước, tính cả `from`; nhờ vậy mỗi TF chỉ 1 request cho đúng 500 nến đóng (M1: 1000) và không dính nến đang chạy.
- **Rate limit**: tối đa 2 request candles/giây → exporter giãn cách ≥650ms giữa các TF; tự retry khi 429/5xx/network; refresh vòng 10s.
- **Ticks (WebSocket)**: ký handshake GET tới `/v1/server-events/accounts/{id}/ws/ticks`, subprotocol `exness-ws-protocol`, subscribe `ticks` cho `XAUUSD`; tick bid/ask realtime ghi debounce ~200ms; tự reconnect backoff 1s → 30s.
- **Ghi file atomic** qua file `.tmp` + rename; lỗi một TF giữ nguyên dữ liệu TF đó từ vòng trước.
- **Timsestamps**: tất cả UTC; `updated_at` dùng giờ hiện tại lúc ghi để backend freshness check (max 180s).

## Go-live / vận hành

- `scripts/local-exness-api/exness_api_exporter.mjs` được `scripts/local-wsl/start-bot.ps1` tự khởi động (đồng thời dừng legacy Python exporter để không 2 tiến trình cùng ghi một file).
- `scripts/local-wsl/stop-bot.ps1` dừng cả exporter mới, legacy exporter, API, WSL và MT5.
- Log: `gold-signal-bot/logs/exness_api_exporter.out.log` / `.err.log`.
- MT5 terminal không còn được start tự động; có thể đóng để tiết kiệm RAM.

## Kiểm tra nhanh

- Feed tươi: file `xauusd_bars.json`/`xauusd_m1.json` được cập nhật trong ~10s.
- Health: `curl http://127.0.0.1:8090/api/health` → `status=healthy`, `feedOk=true`, `dataSource=EXNESS`.
- Log exporter: có `ticks WebSocket connected` và `candles refreshed ... (M15=500 H1=500 H4=500 D1=500 M1=1000)`.

## Rust sidecar exporter (mới — staging verified, chưa cutover)

- Code: `gold-signal-bot/rust-backend/src/exness_api_exporter.rs` + binary `src/bin/exness_api_exporter.rs`.
- Build trong WSL (tạm `.wslconfig` 3GB rồi trả 512MB):
  ```bash
  cargo build --release --bin exness_api_exporter
  # binary: target/release/exness_api_exporter (~7.6MB)
  ```
- Chạy thử ghi staging:
  ```bash
  ./exness_api_exporter --once \
    --env="/mnt/c/Users/HOAN DO/.exness/api.env" \
    --cache-dir="/mnt/c/Users/HOAN DO/.exness" \
    --out-dir="/mnt/c/.../staging_rust"
  ```
- CLI hỗ trợ `--once`, `--env=`, `--out-dir=`, `--cache-dir=`; env `EXNESS_API_ENV_FILE`, `EXNESS_API_OUT_DIR`, `EXNESS_API_CACHE_DIR`.
- Kết quả staging: 500×M15/H1/H4/D1 + 1000 M1 khớp Node 100% timestamp/OHLC/volume; daemon RSS ~9.4–9.9MB, 3 thread, CPU ~0.47% một core, heartbeat 10s, WS ticks realtime, SIGTERM sạch.
- **Đã cutover live 2026-12-19**: `start-bot.ps1` dừng legacy Windows exporter, start Rust exporter trong WSL `/opt/xauusd/exness_api_exporter` qua `/opt/xauusd/start-exporter.sh`; `stop-bot.ps1` gọi `/opt/xauusd/stop-exporter.sh`. Node `.mjs` vẫn còn trong repo làm fallback thủ công (backup `start-bot.ps1.node-backup` ở temp). Log live: `/opt/xauusd/logs/exness_api_exporter.log`.
- Lưu ý startup: Rust exporter chỉ ghi `xauusd_bars.json` sau khi đủ 4 TF lõi M15/H1/H4/D1 để tránh API đọc partial feed; heartbeat 10s + tick debounce 200ms; feed chính xác 500×4 + 1000 M1.
- `fetch_history.mjs`: script read-only fetch lịch sử Exness XAUUSD M15/H1/H4 vào `rust-backend/data/backtest/exness_xauusd/` cho backtest Top-Down PA (throttle 650ms, 1000 nến/request); không ảnh hưởng feed live.
