import { Plugin } from "@opencode/plugin/tui"
import { execFile, execFileSync } from "node:child_process"
import { existsSync } from "node:fs"
import { dirname, join } from "node:path"

const ENABLE_FILE = join(".opencode", "xauusd-autostart.enabled")
const DISABLE_ENV = "OPENCODE_XAUUSD_AUTOSTART"

type Action = "start" | "stop"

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
        join(repo, "scripts", "local-wsl", `${action}-bot.ps1`),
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

    const runStart = () => {
      if (running || starting) return
      starting = true
      const start = scriptFor(repo, "start")
      toast("Đang khởi động MT5 + XAU/USD backend (24/7)...", "info")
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
            toast("XAU/USD bot + MT5 đã chạy (24/7; chỉ dừng khi đóng OpenCode)", "success")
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
      } catch {}
      running = false
      starting = false
    }

    runStart()

    return () => {
      runStop()
    }
  },
})
