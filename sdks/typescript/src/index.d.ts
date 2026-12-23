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
   * `input` is also a checkbox, radio button or text area. `select` is also a combobox or list box.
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
  op: "click" | "click_at" | "fill" | "select" | "check" | "key_press" | "scroll" | "navigate";
  /** Node `#id`. Give this or `target`, not both. */
  id?: number;
  target?: Target;
  /** fill: the text. select: the whole text of the option, or its value. */
  value?: string;
  checked?: boolean;
  /** One character, or a name like `Enter`, `ArrowDown` or `F5`. No combinations. */
  key?: string;
  url?: string;
  x_pct?: number;
  y_pct?: number;
  dx_px?: number;
  dy_px?: number;
}

export function parseSwe1Frame(bytes: Uint8Array | ArrayBuffer): SweBinaryFrame;

export interface SweClientOptions {
  authToken?: string;
  auth_token?: string;
}

export class SweClient {
  constructor(baseUrl?: string, optionsOrToken?: string | SweClientOptions);
  health(): Promise<{ status: string; active_tabs: number; hibernated_tabs: number; max_tabs: number }>;
  openTab(opts?: {
    url?: string;
    html?: string;
    profile?: string;
    loading_mode?: "lean" | "full";
    alerts_subscribed?: boolean;
  }): Promise<any>;
  listTabs(): Promise<any[]>;
  closeTab(tabId: string): Promise<null>;
  hibernateTab(tabId: string): Promise<any>;
  snapshot(tabId: string): Promise<any>;
  snapshotBinary(tabId: string): Promise<SweBinaryFrame>;
  navigate(tabId: string, url: string): Promise<any>;
  act(tabId: string, batch: ActionOp[], approvalToken?: string): Promise<any>;
  peek(tabId: string, handle: number, maxDim?: number): Promise<Uint8Array>;
  setSiteLoadingMode(tabId: string, hostOrUrl: string, mode: "lean" | "full"): Promise<void>;
  configurePolicy(tabId: string, policy: Record<string, any>): Promise<void>;
  approvePolicy(tabId: string, token: string): Promise<{ approved: boolean }>;
  startTakeover(tabId: string): Promise<{ tab_id: string; token: string; takeover_url: string }>;
  renderTakeoverHtml(token: string): Promise<string>;
  handbackTakeover(token: string): Promise<string>;
}
