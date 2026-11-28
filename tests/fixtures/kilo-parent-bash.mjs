import { execFileSync } from "node:child_process"
import { appendFileSync } from "node:fs"
import { createInterface } from "node:readline"
import { basename, dirname } from "node:path"
import { pathToFileURL } from "node:url"

const [pluginPath, checkout, mode] = process.argv.slice(2)
const workspace = dirname(checkout)
const { default: plugin } = await import(pathToFileURL(pluginPath).href)
const hooks = await plugin({ directory: workspace })
const label = mode === "race" ? "second Bash line" : "from Kilo Bash"
const helper = ["helper", "overlap", "opaque", "read-only", "cold-post", "overlap-race", "new-file"].includes(mode)
const command = helper ? "bash helper.sh " + (mode === "new-file" ? "new.txt" : "shell.txt") : "printf '" + label + "\\n' >> " + JSON.stringify(basename(checkout) + "/shell.txt")
const event = { tool: "bash", sessionID: "test-session-123", callID: helper ? mode : mode === "race" ? "second-shell" : "call-sql-001", args: { command } }
await hooks["tool.execute.before"](event)
execFileSync("bash", ["-c", command], { cwd: workspace })
if (helper) appendFileSync(checkout + (mode.startsWith("overlap") ? "/shell.txt" : "/other.txt"), "concurrent human line\n")
if (mode === "race" || mode === "overlap-race") {
  const rl = createInterface({ input: process.stdin })
  const timer = setTimeout(() => process.exit(2), 45000)
  process.stdout.write("edited\n")
  for await (const line of rl) { if (line === "continue") break }
  rl.close()
  clearTimeout(timer)
}
const finishingHooks = mode === "cold-post" ? await plugin({ directory: workspace }) : hooks
await finishingHooks["tool.execute.after"](event, {})
