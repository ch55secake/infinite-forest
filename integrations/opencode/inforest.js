// Managed by inforest setup.
// OpenCode V2 server plugin. Uses the same CLI as a human or MCP client.
import { execFile } from "node:child_process"
import { randomUUID } from "node:crypto"
import { mkdir, readlink, symlink, unlink } from "node:fs/promises"
import { homedir } from "node:os"
import { basename, join } from "node:path"
import { promisify } from "node:util"

const exec = promisify(execFile)
const owners = join(homedir(), ".forest", "opencode")

async function forest(directory, args, signal) {
  const { stdout } = await exec("inforest", ["-C", directory, "--json", ...args], {
    signal, maxBuffer: 16 * 1024 * 1024,
  })
  return JSON.parse(stdout)
}

const key = directory => `worktree:${directory}`
const ownerFile = claim => join(owners, claim.assignment)

async function owner(claim) {
  try {
    return await readlink(ownerFile(claim))
  } catch (error) {
    if (error.code !== "ENOENT") throw error
  }
}

// Creation has no session ID. Bind the reservation to the first root session
// atomically, even if two OpenCode servers open the same directory.
async function bind(ctx, claim, sessionID) {
  let session = await ctx.session.get({ sessionID })
  while (session.parentID) session = await ctx.session.get({ sessionID: session.parentID })
  await mkdir(owners, { recursive: true, mode: 0o700 })
  try {
    await symlink(session.id, ownerFile(claim))
  } catch (error) {
    if (error.code !== "EEXIST") throw error
    if (await owner(claim) !== session.id) {
      throw new Error("Another OpenCode session owns this worktree. Create a different worktree.")
    }
  }
}

export default {
  id: "inforest",
  async setup(ctx) {
    const { storage } = ctx
    const directory = ctx.location.directory

    async function finish(path, claim) {
      // Never look up a replacement token by branch, even for a forced remove.
      await forest(path, ["release", claim.assignment])
      await storage.remove(key(path))
      if (await owner(claim)) await unlink(ownerFile(claim))
    }

    await ctx.worktree.transform(editor => editor.add({
      id: "inforest",
      async create(input, { signal }) {
        const id = randomUUID()
        const name = basename(input.directory).replace(/[^a-zA-Z0-9_-]/g, "-").slice(0, 60)
        const branch = `opencode/${name}-${id.slice(0, 8)}`
        const session = `opencode:${id}`
        const base = input.branch ?? "HEAD"
        signal.throwIfAborted()
        // Finish the transaction even on cancellation: killing the CLI after
        // it saved the writer but before reading stdout would lose the token.
        const claim = await forest(input.sourceDirectory, [
          "acquire", branch, "--session", session, "--base", base,
        ])
        try {
          signal.throwIfAborted()
          await storage.set(key(claim.path), { session, assignment: claim.assignment })
        } catch (error) {
          await forest(claim.path, ["release", claim.assignment])
          throw error
        }
        return { directory: claim.path }
      },
      async list(source, { signal }) {
        const { worktrees } = await forest(source, ["list"], signal)
        const entries = []
        for (const tree of worktrees) {
          if (!tree.managed || !tree.session?.startsWith("opencode:")) continue
          const claim = await storage.get(key(tree.path))
          if (claim?.session === tree.session) entries.push({ type: "worktree", directory: tree.path })
        }
        return entries
      },
      async remove({ directory }, { signal }) {
        const claim = await storage.get(key(directory))
        if (!claim) throw new Error("No OpenCode assignment for this worktree")
        const sessionID = await owner(claim)
        if (sessionID) {
          const { time } = await ctx.session.get({ sessionID })
          if (time.busy && time.busy > (time.idle ?? 0)) {
            throw new Error("Stop the OpenCode session before releasing its worktree")
          }
        }
        signal.throwIfAborted()
        await finish(directory, claim)
      },
    }))

    const claim = await storage.get(key(directory))
    if (!claim) {
      await ctx.session.hook("context", event => {
        event.system.push({
          type: "text",
          text: "For isolated work, use the inforest skill and native worktree tools. Move the session into the returned directory before editing.",
        })
      })
      return
    }
    const admitted = new Set()
    async function check({ sessionID }) {
      admitted.delete(sessionID)
      const { worktrees } = await forest(directory, ["list"])
      if (!worktrees.some(t => t.path === directory && t.session === claim.session && !t.locked)) {
        throw new Error("Infinite Forest assignment changed. Inspect the worktree before continuing.")
      }
      await bind(ctx, claim, sessionID)
      admitted.add(sessionID)
    }
    await ctx.session.hook("prompt", check)
    // A move can continue the agent loop without submitting another prompt.
    await ctx.session.hook("context", event => {
      if (!admitted.has(event.sessionID)) return check(event)
    })

    const controller = new AbortController()
    const events = ctx.event.subscribe({
      signal: controller.signal, types: ["session.archived", "session.deleted"],
    })
    void (async () => {
      for await (const event of events) {
        if (await owner(claim) === event.data.sessionID) {
          await finish(directory, claim)
          break
        }
      }
    })().catch(error => {
      if (!controller.signal.aborted) console.error("inforest:", error.message)
    })
    return () => controller.abort()
  },
}
