import {
  isMemoryError,
  Memory,
  type MemoryError,
  type MemoryOptions,
  type ReviewSearchResult,
  type WorkspaceSearchError,
} from "../index"

const projectOptions: MemoryOptions = { path: "./project" }
const client = new Memory(projectOptions)
const initializedClient: Memory = Memory.init({ path: "./new-project" })
const remoteClient = new Memory({ baseUrl: "http://127.0.0.1:8000" })
const session = client.session("alice", "conversation-1")

void client.add([{ role: "user", content: "Remember this." }], "alice", {
  requestId: "request-1",
})
void session.search("What did Alice say?", { topK: 5 })
void session.search("What did Alice say?", { validAt: "2026-03-01", knownAt: "2026-04-01" })
void remoteClient.workspaceSearch("where is the guide?", "codex", { topK: 5 })
void remoteClient.reviewSearch("workspace:search-1", undefined, { provider: "codex" })
void remoteClient.reviewSearch(undefined, undefined, { provider: "codex", pageSize: 10 })
void remoteClient.reviewSearch("memory:search-1", "alice").then((result) => result.prior_feedback)
void remoteClient.reviewSearch(undefined, undefined, { provider: "codex" }).then(
  (result: ReviewSearchResult) => {
    if ("searches" in result) return result.searches.length
    if ("status" in result) return result.message
    return result.prior_feedback
  },
)
void remoteClient.refresh()

function getMemoryErrorCode(error: unknown): MemoryError["code"] | undefined {
  return isMemoryError(error) ? error.code : undefined
}

function workspaceSearchErrorFields(error: unknown): string | undefined {
  if (!isMemoryError(error) || error.code !== "WORKSPACE_SEARCH") return undefined
  const typedError: WorkspaceSearchError = error
  return `${typedError.status}:${typedError.message}:${typedError.search_id}`
}

void initializedClient
void getMemoryErrorCode
void workspaceSearchErrorFields
