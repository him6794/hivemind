export interface RoutingOptions {
  mode?: 'auto' | 'manual' | 'single' | 'distributed';
  targetWorker?: string;
  targetWorkers?: string[];
  deviceTag?: string;
  hardware?: 'cpu' | 'gpu' | 'npu';
  ownDevicesOnly?: boolean;
  trustTier?: 'tier0_private' | 'tier1_public' | 'tier2_tee';
  overflowPolicy?: 'strict_private' | 'prefer_private_then_public';
}

export class HivemindError extends Error {
  status: number;
  code: string | null;
  constructor(status: number, message: string, code?: string | null);
}

export class WaitTimeout extends HivemindError {
  constructor(message: string);
}

export interface WaitOptions {
  pollMs?: number;
  timeoutMs?: number;
  signal?: AbortSignal;
}

export function buildRoutingHeaders(routing?: RoutingOptions): Record<string, string>;
export function parseSseStream(stream: ReadableStream<Uint8Array>): AsyncGenerator<Record<string, unknown>>;

export class HivemindClient {
  baseUrl: string;
  constructor(baseUrl: string, token: string, opts?: { fetchImpl?: typeof fetch });
  /** Signs in with an account. The password is sent once and is not kept. */
  static login(baseUrl: string, username: string, password: string, opts?: { fetchImpl?: typeof fetch }): Promise<HivemindClient>;
  listModels(): Promise<Array<Record<string, unknown>>>;
  chatCompletions(req: {
    model: string;
    messages: Array<{ role: string; content: string }>;
    maxTokens?: number;
    temperature?: number;
    topP?: number;
    stop?: string[];
    routing?: RoutingOptions;
    signal?: AbortSignal;
  }): Promise<{ data: Record<string, unknown>; headers: Record<string, string | null> }>;
  /** Throws if the answer breaks off. Leaving the loop early stops the model and its cost. */
  streamChatCompletions(req: {
    model: string;
    messages: Array<{ role: string; content: string }>;
    maxTokens?: number;
    temperature?: number;
    topP?: number;
    stop?: string[];
    routing?: RoutingOptions;
    signal?: AbortSignal;
  }): AsyncGenerator<Record<string, unknown>>;
  completions(req: {
    model: string;
    prompt: string;
    maxTokens?: number;
    temperature?: number;
    routing?: RoutingOptions;
    signal?: AbortSignal;
  }): Promise<{ data: Record<string, unknown>; headers: Record<string, string | null> }>;
  submitWasmTask(req: {
    taskId: string;
    wasmBase64: string;
    inputJson?: string;
    maxCpt?: number;
  }): Promise<Record<string, unknown>>;
  createJob(req: {
    name?: string;
    taskSource: string;
    inputs: unknown[];
    perItemMaxCpt: number;
    jobMaxCpt?: number;
    /** A last task over every input's output as a JSON array in input order; one more item under the same caps. */
    reduceSource?: string;
  }): Promise<Record<string, unknown>>;
  /** Runs an hcode function once on the Master's machine and prices it. Nothing is charged. */
  dryRun(req: { taskSource: string; inputJson?: string; replicas?: number }): Promise<Record<string, unknown>>;
  submitTask(req: {
    taskId: string;
    taskSource: string;
    inputJson?: string;
    maxCpt: number;
    replicas?: number;
  }): Promise<Record<string, unknown>>;
  taskLog(taskId: string): Promise<string>;
  getTask(taskId: string): Promise<Record<string, unknown> | null>;
  cancelTask(taskId: string): Promise<Record<string, unknown>>;
  /** Waits until the task ends. An outage of the Master does not end the wait. */
  waitForTask(taskId: string, opts?: WaitOptions): Promise<Record<string, unknown>>;
  getJob(jobId: string): Promise<Record<string, unknown>>;
  listJobItems(jobId: string, page?: { offset?: number; limit?: number }): Promise<Record<string, unknown>>;
  listJobs(): Promise<Array<Record<string, unknown>>>;
  iterJobItems(jobId: string, opts?: { pageSize?: number }): AsyncGenerator<Record<string, unknown>>;
  cancelJob(jobId: string): Promise<Record<string, unknown>>;
  /** Waits until a job, or a pipeline by its id, ends. An outage of the Master does not end the wait. */
  waitForJob(jobId: string, opts?: WaitOptions): Promise<Record<string, unknown>>;
  createDagPipeline(req: {
    name: string;
    budgetCpt: number;
    nodes: Array<Record<string, unknown>>;
  }): Promise<Record<string, unknown>>;
  getDagPipeline(pipelineId: string): Promise<Record<string, unknown>>;
  cancelDagPipeline(pipelineId: string): Promise<Record<string, unknown>>;
  claimAllowance(): Promise<Record<string, unknown>>;
  /** Needs a sign-in token. `api_token` is returned once. */
  createToken(name: string, opts?: { expiresInDays?: number }): Promise<Record<string, unknown>>;
  listTokens(): Promise<Array<Record<string, unknown>>>;
  revokeToken(tokenId: string): Promise<Record<string, unknown>>;
  listDevices(): Promise<Array<Record<string, unknown>>>;
  networkStatus(): Promise<Record<string, unknown>>;
}
