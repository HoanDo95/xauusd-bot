//+------------------------------------------------------------------+
//| XauusdExport.mq5                                                 |
//| Read-only MT5 exporter for the XAU/USD signal bot.               |
//| Writes closed M15/H1/H4/D1 bars + tick to MQL5\Files\             |
//| xauusd_bars.json and 1000 closed M1 bars to xauusd_m1.json.       |
//| NEVER places orders.                                              |
//+------------------------------------------------------------------+
#property copyright "XAU/USD Bot local exporter"
#property version   "1.00"
#property strict
#property description "Read-only XAUUSDm OHLCV exporter for gold-signal-bot"

input int InpBarsPerTF = 500;          // Closed bars per timeframe (M15/H1/H4/D1)
input int InpM1Bars    = 1000;         // Closed M1 bars (monitor/research)
input int InpTimerSecs = 10;           // Timer interval (file rewrite cadence; bot max age 180s)

string g_symbol;
string g_server;
long   g_serverOffsetSec = 0;

//+------------------------------------------------------------------+
//| Convert MT5 server time to UTC (server timezone is whole hours   |
//| or 30/45-min offsets; keep 15-minute resolution).                |
//+------------------------------------------------------------------+
datetime ServerToUtc(datetime serverTime)
{
   long utc = (long)serverTime - g_serverOffsetSec;
   if(utc < 0)
      utc = 0;
   return (datetime)utc;
}

//+------------------------------------------------------------------+
//| Format UTC timestamp as YYYY.MM.DD HH:MM:SS                      |
//+------------------------------------------------------------------+
string FormatUtc(datetime t)
{
   MqlDateTime dt;
   TimeToStruct(t, dt);
   return StringFormat("%04d.%02d.%02d %02d:%02d:%02d",
                       dt.year, dt.mon, dt.day, dt.hour, dt.min, dt.sec);
}

//+------------------------------------------------------------------+
//| Append one closed bar JSON object. Returns false when data gap.  |
//+------------------------------------------------------------------+
bool AppendRates(string &out, string tfName, ENUM_TIMEFRAMES tf, int count, bool &first)
{
   if(count <= 0)
      return true;
   MqlRates rates[];
   ArraySetAsSeries(rates, true);
   // start_pos=1 skips the forming bar (index 0).
   int copied = CopyRates(g_symbol, tf, 1, count, rates);
   if(copied <= 0)
      return false;

   // CopyRates with as-series returns newest first; write oldest first.
   for(int i = copied - 1; i >= 0; --i)
   {
      if(!first)
         out += ",";
      first = false;
      out += "{\"t\":" + IntegerToString((long)ServerToUtc(rates[i].time))
           + ",\"o\":" + DoubleToString(rates[i].open, _Digits)
           + ",\"h\":" + DoubleToString(rates[i].high, _Digits)
           + ",\"l\":" + DoubleToString(rates[i].low, _Digits)
           + ",\"c\":" + DoubleToString(rates[i].close, _Digits)
           + ",\"v\":" + DoubleToString((double)rates[i].tick_volume, 0) + "}";
   }
   return true;
}

//+------------------------------------------------------------------+
//| Write text atomically: tmp file then delete target / rename.     |
//+------------------------------------------------------------------+
bool WriteAtomicJson(string fileName, string content)
{
   string tmpName = fileName + ".tmp";
   ResetLastError();
   int h = FileOpen(tmpName, FILE_WRITE | FILE_TXT | FILE_ANSI);
   if(h == INVALID_HANDLE)
      return false;
   FileWriteString(h, content);
   FileClose(h);

   FileDelete(fileName);
   if(!FileMove(tmpName, 0, fileName, FILE_REWRITE))
   {
      // Some terminals refuse overwrite in one step; retry after delete
      // (already deleted) with a short sleep is unnecessary in OnTimer.
      ResetLastError();
      FileMove(tmpName, 0, fileName, FILE_REWRITE);
   }
   return true;
}

//+------------------------------------------------------------------+
//| Build and write xauusd_bars.json                                  |
//+------------------------------------------------------------------+
bool WriteBarsFile()
{
   MqlTick tick;
   if(!SymbolInfoTick(g_symbol, tick))
      return false;

   string json;
   json += "{";
   json += "\"symbol\":\"" + g_symbol + "\",";
   json += "\"server\":\"" + g_server + "\",";
   json += "\"updated_at\":\"" + FormatUtc(TimeGMT()) + "\",";
   json += "\"tick\":{\"bid\":" + DoubleToString(tick.bid, _Digits)
         + ",\"ask\":" + DoubleToString(tick.ask, _Digits)
         + ",\"time\":" + IntegerToString((long)ServerToUtc(tick.time)) + "},";
   json += "\"timeframes\":{";

   string tfNames[4] = {"M15", "H1", "H4", "D1"};
   ENUM_TIMEFRAMES tfs[4] = {PERIOD_M15, PERIOD_H1, PERIOD_H4, PERIOD_D1};
   for(int k = 0; k < 4; ++k)
   {
      string bars = "";
      bool first = true;
      if(!AppendRates(bars, tfNames[k], tfs[k], InpBarsPerTF, first))
         return false;
      if(k > 0)
         json += ",";
      json += "\"" + tfNames[k] + "\":[" + bars + "]";
   }
   json += "}}";
   return WriteAtomicJson("xauusd_bars.json", json);
}

//+------------------------------------------------------------------+
//| Build and write xauusd_m1.json (optional monitor/research)        |
//+------------------------------------------------------------------+
bool WriteM1File()
{
   string bars = "";
   bool first = true;
   if(!AppendRates(bars, "M1", PERIOD_M1, InpM1Bars, first))
      return true; // optional; never block the main feed

   MqlTick tick;
   if(!SymbolInfoTick(g_symbol, tick))
      return false;

   string json = "{";
   json += "\"symbol\":\"" + g_symbol + "\",";
   json += "\"server\":\"" + g_server + "\",";
   json += "\"updated_at\":\"" + FormatUtc(TimeGMT()) + "\",";
   json += "\"bars\":[" + bars + "]";
   json += "}";
   return WriteAtomicJson("xauusd_m1.json", json);
}

//+------------------------------------------------------------------+
//| Init: validate symbol + server, write once immediately            |
//+------------------------------------------------------------------+
int OnInit()
{
   g_symbol = _Symbol;
   g_server = AccountInfoString(ACCOUNT_SERVER);
   if(g_server == "")
      g_server = "UNKNOWN";

   long rawOffset = (long)TimeTradeServer() - (long)TimeGMT();
   if(rawOffset >= 0)
      g_serverOffsetSec = ((rawOffset + 450) / 900) * 900;
   else
      g_serverOffsetSec = ((rawOffset - 450) / 900) * 900;
   Print("XauusdExport: server clock offset vs GMT = ", g_serverOffsetSec, " sec");

   if(!WriteBarsFile())
   {
      Print("XauusdExport: initial WriteBarsFile failed, error=", GetLastError());
   }
   WriteM1File();
   EventSetTimer(MathMax(1, InpTimerSecs));
   Print("XauusdExport started: symbol=", g_symbol, " server=", g_server,
         " barsPerTF=", InpBarsPerTF, " timerSecs=", InpTimerSecs);
   return(INIT_SUCCEEDED);
}

void OnDeinit(const int reason)
{
   EventKillTimer();
}

void OnTimer()
{
   if(!WriteBarsFile())
      Print("XauusdExport: WriteBarsFile failed, error=", GetLastError());
   WriteM1File();
}

void OnTick()
{
   // Export is timer-driven; avoid rewriting on every tick.
}

//+------------------------------------------------------------------+
//| Explicitly do nothing on trade events (read-only exporter).      |
//+------------------------------------------------------------------+
void OnTrade()
{
}
//+------------------------------------------------------------------+
