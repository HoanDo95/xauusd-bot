import { Plugin } from "@opencode/plugin/tui"
import { execFile, execFileSync } from "node:child_process"
import { existsSync } from "node:fs"
import { dirname, join } from "node:path"

const ENABLE_FILE = join(".opencode", "xauusd-autostart.enabled")
const DISABLE_ENV = "OPENCODE_XAUUSD_AUTOSTART"

type Action = "start" | "stop"

/**
 * Local-build schedule: bot + MT5 only run 08:00–01:00 Asia/Ho_Chi_Minh.
 * Returns true when now is inside [08:00, 24:00) or [00:00, 01:00).
 */
function inActiveWindow(nowMs = Date.now()): boolean {
  const vn = new Date(nowMs + 7 * 60 * 60 * 1000)
  const minutes = vn.getUTCHours() * 60 + vn.getUTCMinutes()
  return minutes >= 8 * 60 || minutes < 60
}

function msUntilNextWindow(nowMs = Date.now()): number {
  const vn = new Date(nowMs + 7 * 60 * 60 * 1000)
  const minutes = vn.getUTCHours() * 60 + vn.getUTCMinutes()
  const ms = vn.getUTCSeconds() * 1000 + vn.getUTCMilliseconds()
  if (minutes >= 8 * 60) {
    // After 08:00 inside window; next window is tomorrow 08:00.
    return (24 * 60 - minutes) * 60 * 1000 - ms
  }
  if (minutes < 60) {
    // 00:00–00:59 still inside window; next window is today 08:00.
    return (8 * 60 - minutes) * 60 * 1000 - ms
  }
  // 01:00–07:59 closed; opens at 08:00 today.
  return (8 * 60 - minutes) * 60 * 1000 - ms
}

function findRepo(start: string): string | null {
  let directory = start
  for (;;) {
    if (existsSync(join(directory, "docker-compose.yml"))) return directory
    const nested = join(directory, "gold-signal-bot")
    if (existsSync(join(nested, "docker-compose.yml"))) return nested
    const parent = dirname(directory)
    if (parent === directory) return null
    directory = parent
  }
}

function scriptFor(repo: string, action: Action) {
  if (process.platform === "win32") {
    return {
      command: "powershell.exe",
      args: [
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        join(repo, "scripts", "windows", `${action}-bot.ps1`),
      ],
    }
  }
  return {
    command: "bash",
    args: [join(repo, "scripts", `${action}-bot.sh`)],
  }
}

export default Plugin.define({
  id: "xauusd.autostart.tui",
  setup(context) {
    if (process.env[DISABLE_ENV] === "0") return

    const location = context.location ?? context.data.location.default()
    const startDirectory = location?.directory ?? process.cwd()
    const repo = findRepo(startDirectory)
    if (!repo) return
    if (!existsSync(join(repo, ENABLE_FILE))) return

    const toast = (message: string, variant: "info" | "success" | "error") => {
      try {
        context.ui.toast.show({ message, variant, duration: 5000 })
      } catch {}
    }

    let running = false
    let starting = false
    let stoppedBySchedule = false

    const runStart = () => {
      if (running || starting || !inActiveWindow()) return
      starting = true
      const start = scriptFor(repo, "start")
      toast("Đang khởi động MT5 + XAU/USD backend...", "info")
      execFile(
        start.command,
        start.args,
        { cwd: repo, timeout: 240_000, windowsHide: true },
        (error, _stdout, stderr) => {
          starting = false
          if (error) {
            toast(`Không start được bot: ${stderr || error.message}`, "error")
          } else {
            running = true
            toast("XAU/USD bot + MT5 đã chạy (08:00–01:00)", "success")
          }
        },
      )
    }

    const runStop = () => {
      if (!running && !starting) return
      try {
        const stop = scriptFor(repo, "stop")
        execFileSync(stop.command, stop.args, {
          cwd: repo,
          timeout: 60_000,
          windowsHide: true,
          stdio: "ignore",
        })
        running = false
        starting = false
      } catch {}
    }

    if (inActiveWindow()) {
      runStart()
    } else {
      const waitMin = Math.max(1, Math.ceil(msUntilNextWindow() / 60000))
      toast(`Ngoài khung 08:00–01:00; sẽ tự bật sau ~${waitMin} phút nếu OpenCode còn mở.`, "info")
    }

    // Check twice a minute: start at 08:00, stop at 01:00.
    const timer = setInterval(() => {
      if (inActiveWindow()) {
        if (stoppedBySchedule || (!running && !starting)) {
          stoppedBySchedule = false
          runStart()
        }
      } else if (running || starting) {
        stoppedBySchedule = true
        runStop()
      }
    }, 30_000)

    return () => {
      clearInterval(timer)
      runStop()
    }
  },
})
