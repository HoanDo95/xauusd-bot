# Lấy giá XAUUSD từ MT5 trên Windows

Bot đọc giá MT5 qua script Python [`mt5_bars_exporter.py`](mt5_bars_exporter.py),
không cần gắn EA. Script dùng package chính thức `MetaTrader5` để kết nối vào
terminal MT5 đang mở. Cứ 15 giây nó ghi `data\exness_bars.json`, gồm nến **đã
đóng** M15/H1/H4/D1 (500 nến mỗi khung) và bid/ask hiện tại. Bot Rust đọc file
này khi `data_source = EXNESS`.

Script **chỉ đọc giá**: không đặt lệnh, không đăng nhập, không cần bật Algo
Trading.

## Cài đặt (một lần)

Cần Python 3 trên PATH. Lệnh sau tạo `.venv-mt5` và cài `MetaTrader5`:

```powershell
D:\xauusd-bot\scripts\windows\start-bot.ps1 -Build -NoWeb
```

Bỏ `-NoWeb` khi đã cài Node.js 24 để build luôn dashboard.

## Chạy

1. Mở MT5 và đăng nhập tài khoản Exness.
2. Chạy bot:

   ```powershell
   D:\xauusd-bot\scripts\windows\start-bot.ps1 -NoWeb
   ```

   Script tự tìm `terminal64.exe` đang chạy, khởi động `mt5-exporter`, chờ
   snapshot đầu tiên rồi mới khởi động API.
3. Kiểm tra:

   ```powershell
   D:\xauusd-bot\scripts\windows\status-bot.ps1 -NoWeb
   ```

   Cần thấy `mt5-exporter RUNNING`, file cập nhật dưới 180 giây trước,
   `feedOk=True`, `dataSource=EXNESS`, `volumeSource=EXNESS_TICK`.
4. Dừng toàn bộ (API, dashboard, exporter):

   ```powershell
   D:\xauusd-bot\scripts\windows\stop-bot.ps1
   ```

## Tùy chọn (trong `rust-backend\.env` hoặc tham số của `start-bot.ps1`)

| Biến `.env` | Tham số | Mặc định |
|---|---|---|
| `MT5_TERMINAL_PATH` | `-Mt5TerminalPath` | `terminal64.exe` đang chạy |
| `MT5_SYMBOL` | `-Mt5Symbol` | tự tìm `XAUUSDm`, `XAUUSD`, … rồi bất kỳ `XAUUSD*` (tài khoản Cent: `XAUUSDc`) |
| `MT5_SERVER_UTC_OFFSET` | — | `0` (server Exness chạy GMT+0) |
| — | `-NoMt5` | không chạy exporter |

Nếu máy có nhiều MT5 đang chạy, đặt `MT5_TERMINAL_PATH` để chọn đúng terminal.
Nếu broker không dùng GMT+0, exporter sẽ ghi cảnh báo vào
`data\logs\mt5-exporter.out.log` kèm giá trị `MT5_SERVER_UTC_OFFSET` cần đặt.

## Khi có sự cố

- Xem `data\logs\mt5-exporter.out.log` và `mt5-exporter.err.log`.
- Khi MT5 tắt hoặc mất kết nối, exporter tự kết nối lại. Trong lúc đó file sẽ
  cũ dần, và sau 180 giây bot tự chuyển sang nguồn dự phòng (Binance PAXG /
  TwelveData).
- Chạy thử một lần, không ghi đè file của bot:

  ```powershell
  D:\xauusd-bot\.venv-mt5\Scripts\python.exe -I D:\xauusd-bot\mt5\mt5_bars_exporter.py --once --out $env:TEMP\mt5_test.json
  ```

API lắng nghe trên mọi giao diện mạng và `/api/config` không yêu cầu mật khẩu,
nên chỉ chạy bot trên mạng tin cậy.
