export interface SweBinaryFrame {
  kind: number;
  flags: number;
  payloadLen: number;
  payload: Uint8Array;
}

/**
 * Names one control on the page. The op does nothing unless exactly one control fits. Rows that a
 * long list has not drawn yet are not searched or counted.
 */
export interface Target {
  /**
   * `input` is also a checkbox, radio button or text area. `select` is also a combobox. An option of
   * a list that the page draws itself is a `menu_item`.
   */
  role: "button" | "link" | "input" | "select" | "tab" | "menu_item" | "switch";
  /** The whole label. Case and spaces do not matter. */
  label: string;
  /**
   * Column header to whole cell text, e.g. `{ Invoice: "INV-10" }`. Case matters in the text. An
   * empty cell is `""`. For a control outside of table rows: `{}`.
   */
  row?: Record<string, string>;
  /**
   * Text of the last heading before the control, or of the next one if the control comes before the
   * title of its own card, or `""` if there is none.
   */
  under?: string;
}

export interface ActionOp {
  op: "click" | "click_at" | "fill" | "select" | "check" | "key_press" | "scroll" | "navigate" | "fill_form";
  /** Node `#id`. Give this or `target`, not both. */
  id?: number;
  target?: Target;
  /** fill: the text. select: the whole text of the option, or its value. */
  value?: string;
  checked?: boolean;
  /** One character, or a name like `Enter`, `ArrowDown` or `F5`. No combinations. */
  key?: string;
  url?: string;
  /** fill_form: fills in all fields, or none unless each fits exactly one control. Submits nothing. */
  fields?: { label: string; value?: string; checked?: boolean }[];
  /** fill_form: the heading above the fields. */
  under?: string;
  /** The question the page will ask during this step, word for word, to answer it with yes. */
  dialog?: string;
  x_pct?: number;
  y_pct?: number;
  dx_px?: number;
  dy_px?: number;
}

export class SweHttpError extends Error {
  status: number;
  statusText: string;
  body: string;
  constructor(status: number, statusText: string, body: string);
}

export interface RequestOptions {
  /** Override timeout in milliseconds for this single request. */
  timeoutMs?: number;
  /** Optional AbortSignal for this single request. */
  signal?: AbortSignal;
}

export interface SafetyPolicy {
  allowed_domains?: string[];
  blocked_domains?: string[];
  block_private_networks?: boolean;
  require_approval_for_payments?: boolean;
  require_approval_for_deletions?: boolean;
  require_approval_for_logins?: boolean;
  max_layout_shift_fraction?: number;
}

export interface TargetPatch {
  role?: Target["role"];
  label?: string;
  row?: Record<string, string> | null;
  under?: string | null;
}

/** Exactly one of `save`, `name` and `run_id`. See "Saved tasks" in the README. */
export interface RunRequest {
  save?: string;
  tab_id?: string;
  from?: number;
  to?: number;
  params?: Record<string, string | number | boolean>;
  repeatable?: number[];
  optional?: number[];
  name?: string;
  args?: Record<string, string | number | boolean>;
  run_id?: string;
  patch?: { target?: TargetPatch; expect?: string; wait_s?: number };
  dismiss?: Target;
  approval_token?: string;
}

export function parseSwe1Frame(bytes: Uint8Array | ArrayBuffer): SweBinaryFrame;

export interface SweClientOptions {
  authToken?: string;
  auth_token?: string;
  /** Per-request timeout in milliseconds (defaults to 15000). */
  timeoutMs?: number;
  /** Optional parent AbortSignal applied to all requests from this client. */
  signal?: AbortSignal;
}

export class SweClient {
  constructor(baseUrl?: string, optionsOrToken?: string | SweClientOptions);
  health(reqOpts?: RequestOptions): Promise<{ status: string; active_tabs: number; hibernated_tabs: number; max_tabs: number }>;
  openTab(
    opts?: {
      url?: string;
      html?: string;
      profile?: string;
      loading_mode?: "lean" | "full";
      alerts_subscribed?: boolean;
    },
    reqOpts?: RequestOptions
  ): Promise<any>;
  listTabs(reqOpts?: RequestOptions): Promise<any[]>;
  closeTab(tabId: string, reqOpts?: RequestOptions): Promise<null>;
  hibernateTab(tabId: string, reqOpts?: RequestOptions): Promise<any>;
  snapshot(tabId: string, reqOpts?: RequestOptions): Promise<any>;
  snapshotText(tabId: string, reqOpts?: RequestOptions): Promise<string>;
  snapshotBinary(tabId: string, reqOpts?: RequestOptions): Promise<SweBinaryFrame>;
  wsUrl(tabId: string, opts?: { binary?: boolean; subscribe?: boolean }): string;
  navigate(tabId: string, url: string, reqOpts?: RequestOptions): Promise<any>;
  act(tabId: string, batch: ActionOp[], approvalToken?: string, reqOpts?: RequestOptions): Promise<any>;
  /** Saves a task done in a tab, does it again, or continues it where it stopped. */
  run(request: RunRequest, reqOpts?: RequestOptions): Promise<any>;
  peek(tabId: string, handle: number, maxDim?: number, reqOpts?: RequestOptions): Promise<Uint8Array>;
  setSiteLoadingMode(tabId: string, hostOrUrl: string, mode: "lean" | "full", reqOpts?: RequestOptions): Promise<void>;
  configurePolicy(tabId: string, policy: SafetyPolicy, reqOpts?: RequestOptions): Promise<void>;
  approvePolicy(tabId: string, token: string, reqOpts?: RequestOptions): Promise<{ approved: boolean }>;
  startTakeover(tabId: string, reqOpts?: RequestOptions): Promise<{ tab_id: string; token: string; takeover_url: string }>;
  renderTakeoverHtml(token: string, reqOpts?: RequestOptions): Promise<string>;
  handbackTakeover(token: string, formKey?: string, reqOpts?: RequestOptions): Promise<string>;
}
