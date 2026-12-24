export interface MemoryOptions {
  /** Existing project root whose resident owns the memory service. */
  path?: string
  /** Remote Membrick HTTP service URL. Cannot be combined with path. */
  baseUrl?: string
  /** Optional bearer token for baseUrl. */
  apiKey?: string
  /** Request timeout in milliseconds. Defaults to 30000. */
  requestTimeoutMs?: number
  /** Override the bundled Membrick resident executable used for project connections. */
  residentExecutable?: string
}

export interface Message {
  role: string
  content: string
  timestamp?: number | null
  expires_at_ms?: number | null
  supersedes_id?: string | null
}

export interface MemoryRecord {
  id: string
  content: string
  role: string | null
  user_id: string
  session_id: string | null
  created_at: string | null
  expires_at_ms: number | null
  supersedes_id: string | null
  metadata: Record<string, string>
  /** A person's decision about this memory. Absent while nobody has decided. */
  review?: 'approved' | 'rejected'
}

export interface SearchMemory {
  id: string
  content: string
  score: number
  created_at?: string
  role: string | null
  user_id: string | null
  session_id: string | null
  relation_evidence?: string[]
  comparison_operands?: string[]
  claim_states?: Array<Record<string, unknown>>
  /** When the memory became true. Set by searches with validAt or knownAt. */
  valid_from?: string
  /** When Membrick stored the memory. Set by searches with validAt or knownAt. */
  recorded_at?: string
  /** Set when a person approved this memory. */
  review?: 'approved'
}

export interface MemorySearchResponse {
  search_id: string
  data: SearchMemory[]
}

export interface WorkspaceSearchResponse {
  search_id: string
  results: Array<Record<string, unknown>>
  comparison?: Record<string, unknown>
  feedback_guidance: string
  [key: string]: unknown
}

export interface SearchReviewResponse {
  search_id: string
  reviewed: boolean
  search: Record<string, unknown>
  result: Record<string, unknown>
  documents: Array<Record<string, unknown>>
  prior_feedback: unknown | null
}

export interface SearchReviewPageEntry {
  search_id: string
  search: Record<string, unknown>
  result: Record<string, unknown>
  documents: Array<Record<string, unknown>>
}

export interface SearchReviewPage {
  searches: SearchReviewPageEntry[]
  next_cursor: string | null
  has_more: boolean
  oversized_records_skipped: number
  malformed_records_skipped: number
  first_malformed_offset: number | null
  ambiguous_searches_skipped: number
}

export interface SearchReviewExactIndexing {
  status: 'indexing'
  search_id: string
  indexed_bytes: number
  history_bytes: number
  message: string
}

export interface SearchReviewPageIndexing {
  status: 'indexing'
  searches: unknown[]
  indexed_bytes: number
  history_bytes: number
  message: string
}

export interface SearchReviewHistoryIncomplete {
  status: 'history_incomplete'
  search_id: string
  malformed_records_skipped: number
  oversized_records_skipped: number
  first_malformed_offset: number | null
  message: string
}

export type ReviewSearchResult =
  | SearchReviewResponse
  | SearchReviewPage
  | SearchReviewExactIndexing
  | SearchReviewPageIndexing
  | SearchReviewHistoryIncomplete

export interface AddOptions {
  requestId?: string
  sessionId?: string
  waitForVisibility?: boolean
}

export interface SearchOptions {
  topK?: number
  sessionId?: string
  filters?: Record<string, string>
  scope?: string
  referenceDate?: string
  options?: string[]
  /** Return what was true at this time (RFC 3339 or YYYY-MM-DD). */
  validAt?: string
  /** Use only what had been recorded by this time (RFC 3339 or YYYY-MM-DD). */
  knownAt?: string
}

export interface WorkspaceSearchOptions {
  /** Explicit workspace path; project clients default to their connected root. */
  workspace?: string
  sessionId?: string
  topK?: number
}

export interface WorkspaceReviewOptions {
  provider: string
  /** Explicit workspace path; project clients default to their connected root. */
  workspace?: string
  sessionId?: string
  /** Page token for listing unreviewed workspace searches. */
  cursor?: string
  pageSize?: number
}

export interface ListOptions {
  sessionId?: string
  limit?: number
  cursor?: string
  includeInactive?: boolean
}

export interface UpdateOptions {
  role?: string
  timestamp?: number
  expiresAtMs?: number
}

export interface SessionSearchOptions extends Omit<SearchOptions, 'sessionId'> {}

export type MemoryErrorCode = 'REJECTED' | 'UNCERTAIN' | 'UNAVAILABLE' | 'CONFIGURATION' | 'WORKSPACE_SEARCH'
export interface WorkspaceSearchError extends Error {
  code: 'WORKSPACE_SEARCH'
  status: number
  search_id: string
}
export type MemoryError =
  | (Error & { code: Exclude<MemoryErrorCode, 'WORKSPACE_SEARCH'>; status?: number })
  | WorkspaceSearchError
export declare function isMemoryError(value: unknown): value is MemoryError

export interface ListResponse {
  data: MemoryRecord[]
  next_cursor: string | null
}

export interface AddResponse {
  success: boolean
  request_id: string
  user_id: string
  session_id: string
  adjudication?: unknown
}

export interface AddTransactionRequest {
  request_id: string
  user_id: string
  session_id: string
  messages: Message[]
  metadata?: Record<string, unknown>
}

export declare class Memory {
  static init(options: MemoryOptions): Memory
  constructor(options: MemoryOptions)
  add(messages: Message[], userId: string, options?: AddOptions): Promise<AddResponse>
  addTransaction(requests: AddTransactionRequest[]): Promise<AddResponse[]>
  search(query: string, userId: string, options?: SearchOptions): Promise<MemorySearchResponse>
  workspaceSearch(query: string, provider: string, options?: WorkspaceSearchOptions): Promise<WorkspaceSearchResponse>
  reviewSearch(searchId: string, userId: string): Promise<SearchReviewResponse>
  reviewSearch(searchId: string | undefined, userId: undefined, options: WorkspaceReviewOptions): Promise<ReviewSearchResult>
  get(memoryId: string, userId: string, includeInactive?: boolean): Promise<MemoryRecord | null>
  list(userId: string, options?: ListOptions): Promise<ListResponse>
  update(memoryId: string, userId: string, content: string, options?: UpdateOptions): Promise<MemoryRecord | null>
  delete(memoryId: string, userId: string): Promise<boolean>
  refresh(): Promise<void>
  close(): void
  session(userId: string, sessionId: string): MemorySession
}

/** A client view that pins user and session identity across calls. */
export declare class MemorySession {
  readonly userId: string
  readonly sessionId: string
  close(): void
  add(messages: Message[], options?: Pick<AddOptions, 'requestId' | 'waitForVisibility'>): Promise<AddResponse>
  search(query: string, options?: SessionSearchOptions): Promise<MemorySearchResponse>
  reviewSearch(searchId: string): Promise<SearchReviewResponse>
}

export declare function version(): string
