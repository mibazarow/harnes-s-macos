import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import "./styles.css";

type Json = Record<string, any>;

const $ = <T extends HTMLElement>(selector: string): T => {
  const el = document.querySelector(selector);
  if (!el) throw new Error(`missing element ${selector}`);
  return el as T;
};

let settings: Json = {};
let providers: Json[] = [];
let messages: Json[] = [];
let streaming = false;
let planMode = false;
let editingProvider: Json | null = null;
let settingsTab = "providers";
let secrets: Json[] = [];
let schedules: Json[] = [];
interface ToolTrace {
  key: string;
  name: string;
  summary: string;
  arguments: string;
  output: string;
  isError: boolean;
  running: boolean;
  imagePath: string;
}

interface ChatAttachment {
  name: string;
  path: string;
  kind: string;
  byteCount: number;
}

interface StreamBlock {
  kind: "text" | "tools";
  text: string;
  tools: ToolTrace[];
}
let currentStream: { reasoning: string; blocks: StreamBlock[]; warning: string } | null = null;
let streamingFrame: number | null = null;
let streamingDirty = { text: false, reasoning: false, tools: false, warning: false };
let stickToBottom = true;
let lastTextPaint = 0;
let pendingTextPaintTimer: number | null = null;
let commandsCache: [string, string][] | null = null;
let memorySearchTimer: number | null = null;
let transcriptSearchTimer: number | null = null;
interface QueuedMessage { text: string; plan: boolean; attachments: ChatAttachment[]; }
const messageQueue: QueuedMessage[] = [];
let pendingAttachments: ChatAttachment[] = [];
let attachmentNoticeTimer: number | null = null;
const imagePreviewCache = new Map<string, Promise<string>>();
let subagentMode = false;
let subagentTasks = new Map<string, Json>();
let subagentActivity = new Map<string, string>();
let askQueue: Json[] = [];
let currentAsk: Json | null = null;
let paletteIndex = 0;
let paletteItems: Json[] = [];
let searchMatches: HTMLElement[] = [];
let searchIndex = 0;
const MESSAGE_PAGE_SIZE = 30;
let hasOlderMessages = false;
let loadingOlder = false;

const thread = $("#thread");
const composer = $<HTMLTextAreaElement>("#composer-input");
const btnSend = $<HTMLButtonElement>("#btn-send");
const btnStop = $<HTMLButtonElement>("#btn-stop");
const btnNewTask = $<HTMLButtonElement>("#btn-new-task");
const composerBox = document.querySelector<HTMLElement>(".composer");
const settingsOverlay = $("#settings-overlay");
const memoryOverlay = $("#memory-overlay");
const paletteOverlay = $("#palette-overlay");
const searchBar = $("#search-bar");
const slashHints = $("#slash-hints");
const paletteInput = $<HTMLInputElement>("#palette-input");

const MOD = navigator.platform.toLowerCase().includes("mac") ? "⌘" : "Ctrl+";

function applyPlatformHints(): void {
  const hints: Record<string, [string, string]> = {
    "btn-memory": ["Память", `${MOD}⇧M`],
    "btn-plan": ["Режим плана", `${MOD}⇧P`],
    "btn-search": ["Найти в чате", `${MOD}F`],
    "btn-palette": ["Палитра команд", `${MOD}K`],
    "btn-settings": ["Настройки", `${MOD},`],
  };
  for (const [id, [label, hint]] of Object.entries(hints)) {
    const element = document.getElementById(id);
    if (!element) continue;
    element.title = `${label} (${hint})`;
    if (id === "btn-palette") element.textContent = hint;
  }
}

const PALETTE = [
  { title: "Новая задача субагенту", hint: "+", action: "subagent" },
  { title: "Память…", hint: `${MOD}⇧M`, action: "memory" },
  { title: "Настройки", hint: `${MOD},`, action: "settings" },
  { title: "Режим плана", hint: `${MOD}⇧P`, action: "plan" },
  { title: "Очистить вид", hint: `${MOD}⇧K`, action: "clear" },
  { title: "Остановить", hint: "Esc", action: "stop" },
  { title: "/compact — сжать историю", hint: "команда", command: "/compact" },
  { title: "/memory — статистика памяти", hint: "команда", command: "/memory" },
  { title: "/remember — запомнить факт", hint: "команда", command: "/remember " },
  { title: "/secret — секреты (маски)", hint: "команда", command: "/secret" },
  { title: "/skills — скиллы", hint: "команда", command: "/skills" },
  { title: "/help — все команды", hint: "команда", command: "/help" },
];

function escapeHtml(text: string): string {
  return text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}

function parseAttachments(raw: unknown): ChatAttachment[] {
  let list: unknown[] = [];
  if (Array.isArray(raw)) {
    list = raw;
  } else if (typeof raw === "string" && raw.trim()) {
    try {
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed)) list = parsed;
    } catch {
      return [];
    }
  }
  return list
    .filter((item): item is Json => Boolean(item) && typeof item === "object" && typeof (item as Json).path === "string")
    .map((item) => ({
      name: String(item.name ?? item.path),
      path: String(item.path),
      kind: String(item.kind ?? "other"),
      byteCount: Number(item.byteCount ?? item.byte_count ?? 0) || 0,
    }));
}

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "";
  const units = ["Б", "КБ", "МБ", "ГБ"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const rounded = unit === 0 || value >= 10 ? Math.round(value) : Number(value.toFixed(1));
  return `${rounded} ${units[unit]}`;
}

function attachmentIcon(kind: string): string {
  if (kind === "folder") {
    return `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3.5 6.5A1.5 1.5 0 0 1 5 5h4.6a1.5 1.5 0 0 1 1.06.44L12 6.8h7A1.5 1.5 0 0 1 20.5 8.3v8.7A1.5 1.5 0 0 1 19 18.5H5A1.5 1.5 0 0 1 3.5 17z"/></svg>`;
  }
  if (kind === "image") {
    return `<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3.5" y="4.5" width="17" height="15" rx="2"/><circle cx="8.5" cy="9.5" r="1.4"/><path d="m4.5 16 4.5-4.2 3.2 2.8 2.4-2 4.9 4.1"/></svg>`;
  }
  return `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6.5 3.5h7.2L18 7.8v11.7a1 1 0 0 1-1 1H6.5a1 1 0 0 1-1-1v-15a1 1 0 0 1 1-1z"/><path d="M13.5 3.7v4.4h4.3"/></svg>`;
}

function loadImagePreview(path: string, maxSide: number): Promise<string> {
  const key = `${maxSide}:${path}`;
  let pending = imagePreviewCache.get(key);
  if (!pending) {
    pending = invoke<string>("image_preview", { path, maxSide });
    imagePreviewCache.set(key, pending);
  }
  return pending;
}

function hydrateImagePreviews(root: ParentNode): void {
  root.querySelectorAll<HTMLImageElement>("img[data-image-preview]").forEach((img) => {
    const path = img.dataset.imagePreview ?? "";
    if (!path) return;
    const maxSide = Number(img.dataset.previewMax ?? 900);
    if (img.dataset.previewStarted === path) return;
    img.dataset.previewStarted = path;
    loadImagePreview(path, Number.isFinite(maxSide) && maxSide > 0 ? maxSide : 900)
      .then((url) => {
        img.src = url;
        img.classList.add("loaded");
        img.closest(".image-preview")?.classList.add("loaded");
        img.closest(".attachment-chip")?.classList.add("preview-loaded");
      })
      .catch(() => {
        img.classList.add("failed");
        img.closest(".image-preview")?.classList.add("failed");
        img.closest(".attachment-chip")?.classList.add("preview-failed");
      });
  });
}

function highlightCode(code: string): string {
  let html = escapeHtml(code);
  html = html.replace(/(\/\/[^\n]*|#[^\n]*)/g, '<span class="tok-c">$1</span>');
  html = html.replace(/(&quot;[^&\n]*?&quot;|'[^'\n]*')/g, '<span class="tok-s">$1</span>');
  html = html.replace(/\b(fn|let|mut|pub|struct|enum|impl|use|mod|return|if|else|match|for|while|true|false|null|nil|function|const|async|await|def|class|import|from|SELECT|CREATE|TABLE|INSERT|UPDATE|DELETE|FROM|WHERE)\b/g, '<span class="tok-k">$1</span>');
  html = html.replace(/\b(\d+(?:\.\d+)?)\b/g, '<span class="tok-n">$1</span>');
  return html;
}

function formatInlineSegment(text: string): string {
  let html = escapeHtml(text);
  const stashed: string[] = [];
  const stash = (markup: string): string => {
    const token = `\u0000L${stashed.length}\u0000`;
    stashed.push(markup);
    return token;
  };
  // Images first: remote pictures load directly, local paths go through image_preview.
  html = html.replace(/!\[([^\]]*)\]\(([^)\n]+)\)/g, (_match, alt: string, rawTarget: string) => {
    const target = rawTarget.trim().replace(/\s+&quot;.*&quot;$/, "").replace(/^&lt;(.*)&gt;$/, "$1");
    const altText = alt || "изображение";
    if (/^https?:\/\//i.test(target)) {
      return stash(`<a href="${target}" target="_blank" rel="noreferrer"><img class="md-image" src="${target}" alt="${altText}" loading="lazy"></a>`);
    }
    const local = target.startsWith("file://") ? target.slice("file://".length) : target;
    return stash(`<span class="image-preview md-image-preview"><span class="image-fallback">${attachmentIcon("image")}<span>${altText}</span></span><img class="md-image" data-image-preview="${local}" data-preview-max="900" alt="${altText}" /></span>`);
  });
  // Markdown links next, then bare URLs; placeholders keep emphasis/link passes apart.
  html = html.replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g, (_match, label: string, url: string) =>
    stash(`<a href="${url}" target="_blank" rel="noreferrer">${label}</a>`)
  );
  html = html.replace(/https?:\/\/[^\s<]+/g, (raw: string) => {
    let url = raw;
    let trailing = "";
    while (url.length > 0 && /[.,;:!?)]/.test(url[url.length - 1])) {
      trailing = url[url.length - 1] + trailing;
      url = url.slice(0, -1);
    }
    if (!url || url === "http://" || url === "https://") return raw;
    return `${stash(`<a href="${url}" target="_blank" rel="noreferrer">${url}</a>`)}${trailing}`;
  });
  html = html.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  html = html.replace(/__([^_]+)__/g, "<strong>$1</strong>");
  html = html.replace(/~~([^~]+)~~/g, "<del>$1</del>");
  html = html.replace(/\*([^*\n]+)\*/g, "<em>$1</em>");
  html = html.replace(/(^|[^\w])_([^_\n]+)_(?=$|[^\w])/g, "$1<em>$2</em>");
  html = html.replace(/&lt;br\s*\/?&gt;/gi, "<br>");
  html = html.replace(/\u0000L(\d+)\u0000/g, (_match, index: string) => stashed[Number(index)] ?? "");
  return html;
}

function inlineMarkdown(text: string): string {
  // Code spans are isolated first so markdown markers inside `code` stay literal.
  const parts = text.split(/(`[^`\n]+`)/g);
  return parts.map((part) => {
    if (part.length >= 2 && part.startsWith("`") && part.endsWith("`")) {
      return `<code>${escapeHtml(part.slice(1, -1))}</code>`;
    }
    return formatInlineSegment(part);
  }).join("");
}

function splitTableRow(line: string): string[] {
  let row = line.trim();
  if (row.startsWith("|")) row = row.slice(1);
  if (row.endsWith("|") && !row.endsWith("\\|")) row = row.slice(0, -1);
  const cells: string[] = [];
  let current = "";
  let escaped = false;
  for (const ch of row) {
    if (escaped) { current += ch; escaped = false; continue; }
    if (ch === "\\") { escaped = true; continue; }
    if (ch === "|") { cells.push(current.trim()); current = ""; continue; }
    current += ch;
  }
  cells.push(current.trim());
  return cells;
}

function isTableSeparator(line: string): boolean {
  if (!line.includes("-")) return false;
  const cells = splitTableRow(line);
  return cells.length > 0 && cells.every((cell) => /^:?-{3,}:?$/.test(cell.trim()));
}

function tableAlign(cell: string): string {
  const value = cell.trim();
  const left = value.startsWith(":");
  const right = value.endsWith(":");
  if (left && right) return "center";
  if (right) return "right";
  if (left) return "left";
  return "";
}

function startsMarkdownBlock(lines: string[], index: number): boolean {
  const line = lines[index];
  if (/^\s*(```|~~~)/.test(line)) return true;
  if (/^\s{0,3}#{1,6}\s+/.test(line)) return true;
  if (/^\s{0,3}>\s?/.test(line)) return true;
  if (/^\s*([-*+]|\d+[.)])\s+/.test(line)) return true;
  if (/^\s{0,3}([-*_])(?:\s*\1){2,}\s*$/.test(line)) return true;
  if (line.includes("|") && index + 1 < lines.length && isTableSeparator(lines[index + 1])) return true;
  return false;
}

function renderMarkdown(text: string): string {
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const html: string[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) { i += 1; continue; }

    const fence = line.match(/^\s*(`{3,}|~{3,})\s*([\w+-]*)\s*$/);
    if (fence) {
      const marker = fence[1][0];
      const lang = (fence[2] || "").replace(/[^a-zA-Z0-9_-]/g, "");
      const closing = marker === "`" ? /^\s*`{3,}\s*$/ : /^\s*~{3,}\s*$/;
      const code: string[] = [];
      i += 1;
      while (i < lines.length && !closing.test(lines[i])) {
        code.push(lines[i]);
        i += 1;
      }
      if (i < lines.length) i += 1;
      html.push(`<pre><code${lang ? ` class="language-${lang}"` : ""}>${highlightCode(code.join("\n"))}</code></pre>`);
      continue;
    }

    const heading = line.match(/^\s{0,3}(#{1,6})\s+(.+?)\s*#*\s*$/);
    if (heading) {
      const level = heading[1].length;
      html.push(`<h${level}>${inlineMarkdown(heading[2])}</h${level}>`);
      i += 1;
      continue;
    }

    if (/^\s{0,3}([-*_])(?:\s*\1){2,}\s*$/.test(line)) {
      html.push("<hr>");
      i += 1;
      continue;
    }

    if (/^\s{0,3}>\s?/.test(line)) {
      const quoted: string[] = [];
      while (i < lines.length && /^\s{0,3}>\s?/.test(lines[i])) {
        quoted.push(lines[i].replace(/^\s{0,3}>\s?/, ""));
        i += 1;
      }
      html.push(`<blockquote>${renderMarkdown(quoted.join("\n"))}</blockquote>`);
      continue;
    }

    if (line.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
      const headers = splitTableRow(line);
      const aligns = splitTableRow(lines[i + 1]).map(tableAlign);
      i += 2;
      const rows: string[][] = [];
      while (i < lines.length && lines[i].trim() && lines[i].includes("|")) {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      const alignAttr = (index: number) => aligns[index] ? ` style="text-align:${aligns[index]}"` : "";
      const headHtml = headers.map((cell, index) => `<th${alignAttr(index)}>${inlineMarkdown(cell)}</th>`).join("");
      const bodyHtml = rows.map((row) =>
        `<tr>${headers.map((_, index) => `<td${alignAttr(index)}>${inlineMarkdown(row[index] ?? "")}</td>`).join("")}</tr>`
      ).join("");
      html.push(`<div class="table-wrap"><table><thead><tr>${headHtml}</tr></thead><tbody>${bodyHtml}</tbody></table></div>`);
      continue;
    }

    const unordered = /^\s*[-*+]\s+/.test(line);
    const ordered = /^\s*\d+[.)]\s+/.test(line);
    if (unordered || ordered) {
      const items: string[] = [];
      while (i < lines.length) {
        const match = ordered ? lines[i].match(/^\s*\d+[.)]\s+(.*)$/) : lines[i].match(/^\s*[-*+]\s+(.*)$/);
        if (!match) break;
        let item = match[1];
        i += 1;
        while (i < lines.length && /^\s{2,}\S/.test(lines[i]) && !/^\s*([-*+]|\d+[.)])\s+/.test(lines[i])) {
          item += ` ${lines[i].trim()}`;
          i += 1;
        }
        let checkbox = "";
        const task = item.match(/^\[([ xX])\]\s+(.*)$/);
        if (task) {
          checkbox = `<input type="checkbox" disabled${task[1].toLowerCase() === "x" ? " checked" : ""}> `;
          item = task[2];
        }
        items.push(`<li${checkbox ? ' class="task-item"' : ""}>${checkbox}${inlineMarkdown(item)}</li>`);
      }
      html.push(ordered ? `<ol>${items.join("")}</ol>` : `<ul>${items.join("")}</ul>`);
      continue;
    }

    const paragraph: string[] = [line];
    i += 1;
    while (i < lines.length && lines[i].trim() && !startsMarkdownBlock(lines, i)) {
      paragraph.push(lines[i]);
      i += 1;
    }
    html.push(`<p>${paragraph.map(inlineMarkdown).join("<br>")}</p>`);
  }

  return html.join("");
}

function parseList(raw: unknown): string[] {
  if (Array.isArray(raw)) return raw.map(String);
  if (typeof raw === "string") {
    try {
      const parsed = JSON.parse(raw);
      return Array.isArray(parsed) ? parsed.map(String) : [];
    } catch { return []; }
  }
  return [];
}

function summaryFromArgs(name: string, rawArguments: string): string {
  let args: Json = {};
  try { args = rawArguments ? JSON.parse(rawArguments) : {}; } catch { args = {}; }
  const text = (key: string): string => typeof args[key] === "string" ? args[key].trim() : "";
  const first = (): string => {
    for (const key of ["command", "query", "path", "url", "source", "name", "title", "alias", "id", "message"]) {
      const value = text(key);
      if (value) return value;
    }
    return "";
  };
  let value = "";
  if (name === "bash") value = text("command").replace(/\s+/g, " ");
  else if (["fs_read", "fs_write", "edit_file", "apply_patch", "doc_read", "doc_write", "image_read", "ocr", "fs_mkdir", "file_versions", "restore_version", "watch"].includes(name)) value = text("path");
  else if (["fs_list", "fs_tree", "index_workspace"].includes(name)) value = text("path") || ".";
  else if (name === "fs_glob" || name === "fs_grep") value = [text("pattern"), text("path")].filter(Boolean).join(" · ");
  else if (name === "fs_copy" || name === "fs_move") value = `${text("from")} → ${text("to")}`;
  else if (name === "webfetch") value = text("url");
  else if (name === "browser") value = [text("action"), text("url")].filter(Boolean).join(": ");
  else if (["websearch", "memory_search", "secret_search", "history_search", "search_code"].includes(name)) value = text("query");
  else if (["secret_get", "secret_save"].includes(name)) value = text("alias");
  else if (name === "memory_add") value = text("text");
  else if (["skill_read", "skill_remove", "skill_install"].includes(name)) value = text("source") || text("name");
  else if (["git_stash", "workspace", "settings", "files", "apps", "windows", "display", "power", "network", "launchd", "observe", "skill_learn", "todowrite"].includes(name)) value = [text("action"), first()].filter((part, index, list) => part && (index === 0 || part !== list[0])).join(": ");
  else if (name === "process") value = [text("action"), text("command") || text("id")].filter(Boolean).join(": ");
  else if (name === "git_commit") value = text("message") ? `commit: ${text("message")}` : "commit";
  else if (name === "schedule_add") value = text("title");
  else if (name === "schedule_remove") value = text("id");
  else value = first();
  if (!value) {
    const flat = rawArguments.replace(/\s+/g, " ").trim();
    value = flat && flat !== "{}" ? flat : name;
  }
  return value.length > 180 ? `${value.slice(0, 179)}…` : value;
}

function prettySummary(name: string, summary: string | undefined, rawArguments: string): string {
  const value = (summary ?? "").trim();
  if (!value || value === name) return summaryFromArgs(name, rawArguments);
  return value;
}

function normalizeTools(events: Json[]): ToolTrace[] {
  const traces: ToolTrace[] = [];
  let anonymous = 0;
  for (const event of events) {
    const type = String(event.type ?? "");
    const name = String(event.name ?? "tool");
    if (type === "toolStarted") {
      traces.push({
        key: `pending-${anonymous++}`, name, summary: prettySummary(name, event.summary, ""),
        arguments: "", output: "", isError: false, running: true, imagePath: "",
      });
      continue;
    }
    if (type === "toolFinished") {
      const callID = String(event.call_id ?? event.callID ?? "");
      let index = callID ? traces.findIndex((trace) => trace.key === callID) : -1;
      if (index < 0) index = traces.findIndex((trace) => trace.running && trace.name === name);
      const argumentsText = String(event.arguments ?? "");
      const entry: ToolTrace = {
        key: callID || `finished-${anonymous++}`,
        name,
        summary: prettySummary(name, event.summary, argumentsText),
        arguments: argumentsText,
        output: String(event.output ?? ""),
        isError: Boolean(event.is_error ?? event.isError),
        running: false,
        imagePath: String(event.image_path ?? event.imagePath ?? ""),
      };
      if (index >= 0) traces[index] = entry; else traces.push(entry);
      continue;
    }
    // Old persisted rows before event pairing: treat as a finished call.
    if (!type && name) {
      const argumentsText = String(event.arguments ?? "");
      traces.push({
        key: `legacy-${anonymous++}`,
        name,
        summary: prettySummary(name, event.summary, argumentsText),
        arguments: argumentsText,
        output: String(event.output ?? ""),
        isError: Boolean(event.is_error ?? event.isError),
        running: Boolean(event.running ?? false),
        imagePath: String(event.image_path ?? event.imagePath ?? ""),
      });
    }
  }
  return traces;
}

function pluralRu(count: number, one: string, few: string, many: string): string {
  const mod10 = count % 10;
  const mod100 = count % 100;
  if (mod10 === 1 && mod100 !== 11) return one;
  if (mod10 >= 2 && mod10 <= 4 && (mod100 < 12 || mod100 > 14)) return few;
  return many;
}

function toolIcon(name: string): string {
  if (name === "bash" || name === "process" || name === "watch") return "❯";
  if (name.startsWith("fs_") || name === "read_many" || name === "apply_patch" || name === "edit_file" || name === "doc_read" || name === "doc_write") return "▤";
  if (name.startsWith("memory_") || name === "history_search" || name === "artifact_read") return "◈";
  if (name.startsWith("secret_")) return "✶";
  if (name.startsWith("skill_") || name === "tool_load") return "✦";
  if (name.startsWith("mcp__") || name.startsWith("mcp_")) return "⇄";
  if (name.startsWith("git")) return "⑂";
  if (name === "webfetch" || name === "websearch" || name === "browser") return "↗";
  if (name === "todowrite" || name === "todo_read") return "☑";
  if (name === "image_read" || name === "ocr" || name === "screenshot") return "▧";
  return "•";
}

function expandedCommand(trace: ToolTrace): string {
  if (!trace.arguments) return "";
  try {
    const args = JSON.parse(trace.arguments) as Json;
    if (trace.name === "bash" && typeof args.command === "string") return args.command;
    if (trace.name === "process" && typeof args.command === "string") return args.command;
  } catch { /* ignore */ }
  return "";
}

function toolStateHtml(tool: ToolTrace): string {
  if (tool.running) return `<span class="tool-state live"><span class="pulse"></span>идёт</span>`;
  if (tool.isError) return `<span class="tool-state bad">ошибка</span>`;
  return `<span class="tool-state ok">готово</span>`;
}

function currentTool(tools: ToolTrace[]): ToolTrace | undefined {
  return tools.find((tool) => tool.running) ?? tools[tools.length - 1];
}

function toolImagesHtml(tools: ToolTrace[]): string {
  const paths: string[] = [];
  for (const tool of tools) {
    if (tool.imagePath && !tool.isError && !paths.includes(tool.imagePath)) paths.push(tool.imagePath);
  }
  if (paths.length === 0) return "";
  return `<div class="tool-images">${paths.map((path) => `<button type="button" class="tool-image-button" data-open-path="${escapeHtml(path)}" title="Открыть изображение">
    <span class="image-preview tool-image-preview"><span class="image-fallback">${attachmentIcon("image")}<span>нет предпросмотра</span></span><img data-image-preview="${escapeHtml(path)}" data-preview-max="900" alt="Изображение из инструмента" /></span>
  </button>`).join("")}</div>`;
}

function renderToolStack(tools: ToolTrace[], animateSwitch = false): string {
  if (tools.length === 0) return "";
  const errors = tools.filter((tool) => tool.isError).length;
  const running = tools.some((tool) => tool.running);
  const current = currentTool(tools);
  const rows = tools.map((tool) => {
    const open = tool.isError || tool.running;
    const command = expandedCommand(tool);
    const showCommand = command && command.replace(/\s+/g, " ").trim() !== tool.summary;
    const output = tool.output || (tool.running ? "Выполняется…" : "Без вывода");
    return `<div class="tool-row ${tool.isError ? "failed" : ""} ${tool.running ? "running" : ""} ${open ? "open" : ""}" data-tool-key="${escapeHtml(tool.key)}">
      <div class="tool-row-head">
        <span class="tool-icon">${toolIcon(tool.name)}</span>
        <span class="tool-name">${escapeHtml(tool.name)}</span>
        <span class="tool-summary" title="${escapeHtml(tool.summary)}">${escapeHtml(tool.summary)}</span>
        ${toolStateHtml(tool)}
        <span class="tool-caret">▸</span>
      </div>
      <div class="tool-row-body">
        ${showCommand ? `<div class="tool-command"><span class="tool-prompt">$</span><span>${escapeHtml(command)}</span></div>` : ""}
        <pre class="tool-output">${escapeHtml(output)}</pre>
      </div>
    </div>`;
  }).join("");
  const currentHead = current
    ? `<div class="tool-stack-head tool-now ${animateSwitch ? "is-switching" : ""} ${current.isError ? "failed" : ""} ${current.running ? "running" : ""}"
        data-tool-name="${escapeHtml(current.name)}" data-tool-summary="${escapeHtml(current.summary)}"
        data-tool-key="${escapeHtml(current.key)}"
        title="Показать все вызовы">
        <span class="tool-icon">${toolIcon(current.name)}</span>
        <span class="tool-name">${escapeHtml(current.name)}</span>
        <span class="tool-summary" title="${escapeHtml(current.summary)}">${escapeHtml(current.summary)}</span>
        <span class="tool-count">${tools.length} ${pluralRu(tools.length, "вызов", "вызова", "вызовов")}</span>
        ${errors && !current.isError ? `<span class="stack-pill bad">${errors} ${pluralRu(errors, "ошибка", "ошибки", "ошибок")}</span>` : ""}
        ${toolStateHtml(current)}
        <span class="tool-caret">▸</span>
      </div>`
    : "";
  return `<div class="tool-stack collapsed ${running ? "is-running" : ""} ${errors ? "has-errors" : ""}">
    ${currentHead}
    ${toolImagesHtml(tools)}
    <div class="tool-rows">${rows}</div>
  </div>`;
}

function messageBlocksHtml(events: Json[], text: string): string {
  type Block = { kind: "text"; text: string } | { kind: "tools"; tools: ToolTrace[] };
  const blocks: Block[] = [];
  const hasOffsets = events.some((event) =>
    typeof event.textOffset === "number" || typeof event.text_offset === "number"
  );
  if (!hasOffsets) {
    // Rows written before textOffset: keep the old layout (calls above the answer text).
    const traces = normalizeTools(events);
    if (traces.length > 0) blocks.push({ kind: "tools", tools: traces });
    if (text.trim()) blocks.push({ kind: "text", text });
  } else {
    const groups: { offset: number; events: Json[] }[] = [];
    for (const event of events) {
      const raw = event.textOffset ?? event.text_offset ?? 0;
      const offset = typeof raw === "number" ? Math.max(0, Math.min(raw, text.length)) : 0;
      const last = groups[groups.length - 1];
      if (last && last.offset === offset) last.events.push(event);
      else groups.push({ offset, events: [event] });
    }
    const prepared: { offset: number; events: Json[] }[] = [];
    for (const group of groups) {
      if (prepared.length) {
        const lastOffset = prepared[prepared.length - 1].offset;
        if (!text.slice(lastOffset, group.offset).trim()) {
          prepared[prepared.length - 1].events.push(...group.events);
          continue;
        }
      }
      prepared.push({ offset: group.offset, events: [...group.events] });
    }
    let cursor = 0;
    for (const group of prepared) {
      const offset = Math.max(cursor, group.offset);
      const chunk = text.slice(cursor, offset);
      if (chunk.trim()) blocks.push({ kind: "text", text: chunk });
      const traces = normalizeTools(group.events);
      if (traces.length > 0) blocks.push({ kind: "tools", tools: traces });
      cursor = offset;
    }
    const tail = text.slice(cursor);
    if (tail.trim()) blocks.push({ kind: "text", text: tail });
  }
  return blocks.map((block) => block.kind === "text"
    ? `<div class="msg-text-block">${renderMarkdown(block.text)}</div>`
    : `<div class="msg-tools-block">${renderToolStack(block.tools)}</div>`
  ).join("");
}

function attachToolHandlers(root: ParentNode): void {
  root.querySelectorAll<HTMLElement>(".tool-stack-head").forEach((head) => {
    head.addEventListener("click", (event) => {
      event.stopPropagation();
      const stack = head.parentElement;
      if (!stack) return;
      // Live calls stay a single line; full breakdown opens once the answer is done.
      if (stack.classList.contains("is-running") || stack.closest("#streaming-msg")) return;
      stack.classList.toggle("collapsed");
      head.title = stack.classList.contains("collapsed") ? "Показать все вызовы" : "Свернуть вызовы";
    });
  });
  root.querySelectorAll<HTMLElement>(".tool-row-head").forEach((head) => {
    head.addEventListener("click", (event) => {
      event.stopPropagation();
      head.parentElement?.classList.toggle("open");
    });
  });
}

function renderReasoning(reasoning: string): string {
  if (!reasoning.trim()) return "";
  return `<div class="reasoning collapsed">
    <div class="rhead"><span class="caret">▾</span><span>Размышления</span></div>
    <div class="rtext">${inlineMarkdown(reasoning)}</div></div>`;
}

function parseToolEvents(raw: unknown): Json[] {
  if (Array.isArray(raw)) return raw as Json[];
  if (typeof raw === "string") {
    try {
      const parsed = JSON.parse(raw);
      return Array.isArray(parsed) ? parsed as Json[] : [];
    } catch { return []; }
  }
  return [];
}

function renderWarning(warning: string): string {
  if (!warning.trim()) return "";
  return `<div class="msg-warning"><span class="msg-warning-icon">⚠</span><span>${escapeHtml(warning)}</span></div>`;
}

function truncationWarningText(reason: string): string {
  if (reason.toLowerCase() === "content_filter") {
    return "Провайдер остановил ответ по своему фильтру содержимого. Продолжение с этого места невозможно.";
  }
  return "Ответ обрезан по лимиту вывода провайдера, а не закончен. Продолжить с этого места нельзя: следующий запрос начнётся заново. Попроси разбить задачу на части или скажи «продолжи» — тогда я перескажу сделанное и пойду дальше.";
}

function taskSummary(task: Json | undefined): string {
  if (!task) return "";
  const summary = String(task.summary ?? "").trim();
  if (summary) return summary;
  const line = String(task.prompt ?? "").split("\n").map((item) => item.trim()).find(Boolean) ?? "задача";
  return line.length > 140 ? `${line.slice(0, 139)}…` : line;
}

function taskStatusLabel(status: string): string {
  if (status === "running") return "выполняется";
  if (status === "complete") return "готово";
  if (status === "failed") return "ошибка";
  if (status === "cancelled") return "остановлена";
  return status || "выполняется";
}

function taskStatusClass(status: string): string {
  return ["running", "complete", "failed", "cancelled"].includes(status) ? status : "running";
}

function taskStatusHtml(taskId: string): string {
  const status = String(subagentTasks.get(taskId)?.status ?? "complete");
  return `<span class="task-status ${taskStatusClass(status)}" data-task-status="${escapeHtml(taskId)}">${escapeHtml(taskStatusLabel(status))}</span>`;
}

function renderSubagentTaskMessage(message: Json): string {
  const taskId = String(message.task_id ?? "");
  const task = subagentTasks.get(taskId);
  const running = String(task?.status ?? "complete") === "running";
  const attachments = parseAttachments(message.attachments);
  const text = String(message.text || "");
  const promptHtml = text
    ? `<div class="subagent-task-prompt">${escapeHtml(text).replace(/\n/g, "<br>")}</div>`
    : "";
  const attachmentsHtml = attachments.length > 0
    ? `<div class="msg-attachments">${attachments.map(renderMessageAttachment).join("")}</div>`
    : "";
  return `<div class="subagent-task-card" data-task-id="${escapeHtml(taskId)}">
    <div class="subagent-task-head">
      <span class="subagent-badge">Субагент</span>
      <span class="subagent-task-title">Задача</span>
      ${taskStatusHtml(taskId)}
      ${running ? `<button type="button" class="task-stop" data-abort-task="${escapeHtml(taskId)}" title="Остановить задачу" aria-label="Остановить задачу">■</button>` : ""}
    </div>
    ${promptHtml}${attachmentsHtml}
  </div>`;
}

function renderSubagentReport(message: Json): string {
  const taskId = String(message.task_id ?? "");
  const summary = taskSummary(subagentTasks.get(taskId)) || "…";
  return `<div class="subagent-report-card" data-task-id="${escapeHtml(taskId)}">
    <div class="subagent-report-quote">
      <div class="quote-label">Ты просил</div>
      <div class="quote-text" data-task-summary="${escapeHtml(taskId)}">${escapeHtml(summary)}</div>
    </div>
    <div class="subagent-report-head">
      <span class="subagent-badge">Субагент</span>
      ${taskStatusHtml(taskId)}
    </div>
    <div class="msg-text-block">${renderMarkdown(message.text || "")}</div>
    ${renderWarning(message.warning || "")}
  </div>`;
}

function renderMessageAttachment(attachment: ChatAttachment): string {
  const path = attachment.path;
  const size = formatBytes(attachment.byteCount);
  if (attachment.kind === "image") {
    return `<div class="att-card att-image-card" data-kind="image">
      <button type="button" class="att-open att-image-button" data-open-path="${escapeHtml(path)}" title="Открыть ${escapeHtml(attachment.name)}">
        <span class="image-preview att-image-preview"><span class="image-fallback">${attachmentIcon("image")}<span>${escapeHtml(attachment.name)}</span></span><img data-image-preview="${escapeHtml(path)}" data-preview-max="900" alt="${escapeHtml(attachment.name)}" /></span>
        <span class="att-caption"><span class="att-name">${escapeHtml(attachment.name)}</span><span class="att-meta">${escapeHtml(size || "изображение")}</span></span>
      </button>
    </div>`;
  }
  const meta = attachment.kind === "folder" ? path : (size || (attachment.kind === "text" ? "текст" : "файл"));
  return `<button type="button" class="att-card att-file-card ${attachment.kind === "folder" ? "folder" : "file"}" data-kind="${escapeHtml(attachment.kind)}" data-open-path="${escapeHtml(path)}" title="Открыть ${escapeHtml(path)}">
    <span class="att-card-icon">${attachmentIcon(attachment.kind)}</span>
    <span class="att-file-body">
      <span class="att-name">${escapeHtml(attachment.name)}</span>
      <span class="att-meta">${escapeHtml(meta)}</span>
    </span>
  </button>`;
}

function messageHtml(message: Json): string {
  const kind = String(message.kind ?? "");
  if (kind === "subagent_task") {
    return `<div class="msg subagent-task" data-id="${message.id ?? ""}"><div class="body">${renderSubagentTaskMessage(message)}</div></div>`;
  }
  if (kind === "subagent_report") {
    return `<div class="msg assistant subagent-report" data-id="${message.id ?? ""}"><div class="body">${renderSubagentReport(message)}</div></div>`;
  }
  const role = message.role === "user" ? "user" : "assistant";
  const tools = parseToolEvents(message.tools);
  let body: string;
  if (role === "user") {
    const text = String(message.text || "");
    const attachments = parseAttachments(message.attachments);
    const textHtml = text ? `<p>${escapeHtml(text).replace(/\n/g, "<br>")}</p>` : "";
    const attachmentsHtml = attachments.length > 0
      ? `<div class="msg-attachments">${attachments.map(renderMessageAttachment).join("")}</div>`
      : "";
    body = `${textHtml}${attachmentsHtml}`;
  } else {
    body = `${renderReasoning(message.reasoning || "")}${messageBlocksHtml(tools, message.text || "")}${renderWarning(message.warning || "")}`;
  }
  return `<div class="msg ${role}" data-id="${message.id ?? ""}"><div class="body">${body}</div></div>`;
}

function attachReasoningHandlers(root: ParentNode): void {
  root.querySelectorAll<HTMLElement>(".reasoning .rhead").forEach((head) => {
    head.addEventListener("click", () => {
      const block = head.parentElement;
      if (!block) return;
      block.classList.toggle("collapsed");
      // While collapsed the live reasoning text is not re-rendered on every token;
      // sync it once when the person opens the block.
      if (!block.classList.contains("collapsed") && block.closest("#streaming-msg") && currentStream) {
        const text = block.querySelector<HTMLElement>(".rtext");
        if (text) text.innerHTML = inlineMarkdown(currentStream.reasoning);
      }
    });
  });
}

function statusLineHtml(reasoning: string): string {
  return `<div class="status-line"><span class="pulse"></span><span>${reasoning.trim() ? "Размышляю…" : "Думаю…"}</span></div>`;
}

function renderStreamBlock(block: StreamBlock, index: number): string {
  if (block.kind === "text") {
    return `<div class="stream-text-block" data-block-index="${index}">${renderMarkdown(block.text)}</div>`;
  }
  return `<div class="stream-tools-block" data-block-index="${index}">${renderToolStack(block.tools)}</div>`;
}

function renderStreamBlocks(stream: { reasoning: string; blocks: StreamBlock[] }): string {
  const hasText = stream.blocks.some((block) => block.kind === "text" && block.text);
  const html = stream.blocks.map(renderStreamBlock).join("");
  return html + (hasText ? "" : statusLineHtml(stream.reasoning));
}

function streamingBodyHtml(stream: { reasoning: string; blocks: StreamBlock[]; warning: string }): string {
  return `<div class="reasoning-slot">${renderReasoning(stream.reasoning)}</div>
    <div class="stream-blocks" data-rendered-blocks="${stream.blocks.length}">${renderStreamBlocks(stream)}</div>
    <div class="warning-slot">${renderWarning(stream.warning)}</div>`;
}

function renderThread(scrollToBottom = true): void {
  const visible = messages;
  if (visible.length === 0 && !currentStream) {
    thread.innerHTML = `<div class="empty">Один чат, одна память. Напиши сообщение — или нажми <code>${MOD}K</code>, чтобы открыть палитру команд.</div>`;
    return;
  }
  let html = "";
  if (messages.length > 0 && (hasOlderMessages || loadingOlder)) {
    html += `<div class="older-sentinel" id="older-sentinel">${loadingOlder ? "Загружаю ранние сообщения…" : "↑ прокрутите вверх, чтобы загрузить ещё"}</div>`;
  }
  html += visible.map(messageHtml).join("");
  if (currentStream) {
    html += `<div class="msg assistant" id="streaming-msg"><div class="body">${streamingBodyHtml(currentStream)}</div></div>`;
  }
  thread.innerHTML = html;
  attachReasoningHandlers(thread);
  attachToolHandlers(thread);
  hydrateImagePreviews(thread);
  thread.querySelector<HTMLElement>("#older-sentinel")?.addEventListener("click", () => void loadOlderMessages());
  if (scrollToBottom) {
    thread.scrollTop = thread.scrollHeight;
    stickToBottom = true;
  }
}

function ensureStepParagraph(text: string): string {
  if (!text) return text;
  if (text.endsWith("\n\n")) return text;
  if (text.endsWith("\n")) return `${text}\n`;
  return `${text}\n\n`;
}

function scheduleStreamingUpdate(part: "text" | "reasoning" | "tools" | "warning"): void {
  streamingDirty[part] = true;
  if (streamingFrame !== null) return;
  streamingFrame = requestAnimationFrame(() => {
    streamingFrame = null;
    flushStreaming();
  });
}

/// One DOM update per animation frame instead of innerHTML on every SSE token.
/// Reasoning and tools are updated only when their data changed, and the user's
/// collapse choice on the reasoning block survives the stream.
function flushStreaming(): void {
  const stream = currentStream;
  if (!stream) return;
  let existing = document.querySelector<HTMLElement>("#streaming-msg");
  if (!existing) {
    renderThread(false);
    existing = document.querySelector<HTMLElement>("#streaming-msg");
    if (!existing) return;
  }
  const body = existing.querySelector<HTMLElement>(".body");
  if (!body) return;

  if (streamingDirty.reasoning) {
    streamingDirty.reasoning = false;
    const slot = body.querySelector<HTMLElement>(".reasoning-slot");
    if (slot) {
      if (!stream.reasoning.trim()) {
        slot.innerHTML = "";
      } else {
        let block = slot.querySelector<HTMLElement>(".reasoning");
        if (!block) {
          slot.innerHTML = renderReasoning(stream.reasoning);
          attachReasoningHandlers(slot);
          block = slot.querySelector<HTMLElement>(".reasoning");
        } else if (!block.classList.contains("collapsed")) {
          const text = block.querySelector<HTMLElement>(".rtext");
          if (text) text.innerHTML = inlineMarkdown(stream.reasoning);
        }
      }
    }
  }

  const renderBlocks = (): HTMLElement | null => {
    const container = body.querySelector<HTMLElement>(".stream-blocks");
    if (!container) return null;
    container.innerHTML = renderStreamBlocks(stream);
    container.dataset.renderedBlocks = String(stream.blocks.length);
    attachToolHandlers(container);
    hydrateImagePreviews(container);
    return container;
  };

  if (streamingDirty.tools) {
    streamingDirty.tools = false;
    renderBlocks();
  }

  if (streamingDirty.warning) {
    streamingDirty.warning = false;
    const slot = body.querySelector<HTMLElement>(".warning-slot");
    if (slot) slot.innerHTML = renderWarning(stream.warning);
  }

  if (streamingDirty.text) {
    const now = performance.now();
    // Markdown is re-rendered at ~30 fps max; tokens keep accumulating in memory
    // and a trailing timer guarantees the final paint even if the stream pauses.
    if (now - lastTextPaint < 32) {
      if (pendingTextPaintTimer === null) {
        pendingTextPaintTimer = window.setTimeout(() => {
          pendingTextPaintTimer = null;
          if (currentStream) scheduleStreamingUpdate("text");
        }, Math.max(1, 32 - (now - lastTextPaint)));
      }
    } else {
      streamingDirty.text = false;
      lastTextPaint = now;
      const container = body.querySelector<HTMLElement>(".stream-blocks");
      if (container) {
        const rendered = Number(container.dataset.renderedBlocks ?? -1);
        const lastIndex = stream.blocks.length - 1;
        const lastBlock = stream.blocks[lastIndex];
        if (rendered !== stream.blocks.length) {
          renderBlocks();
        } else if (lastBlock?.kind === "text") {
          const slot = container.querySelector<HTMLElement>(
            `.stream-text-block[data-block-index="${lastIndex}"]`
          );
          if (slot) {
            slot.innerHTML = renderMarkdown(lastBlock.text);
            hydrateImagePreviews(slot);
            if (lastBlock.text) container.querySelector(".status-line")?.remove();
          }
        }
      }
    }
  }

  if (stickToBottom) {
    const distance = thread.scrollHeight - thread.scrollTop - thread.clientHeight;
    if (distance > 1) thread.scrollTop = thread.scrollHeight;
  }
}

function providerModels(provider: Json): string[] {
  return parseList(provider.models_json);
}

function selectedModelLabel(): string {
  const raw: string = settings.selectedMainModel || "";
  const sep = raw.indexOf("\u001F");
  if (sep > 0) {
    const id = raw.slice(0, sep);
    const model = raw.slice(sep + 1);
    const provider = providers.find((item) => item.id === id);
    return provider ? `${provider.name} · ${model}` : model;
  }
  const provider = providers.find((item) => item.is_default) ?? providers[0];
  if (!provider) return "модель не выбрана";
  const model = provider.default_model ?? providerModels(provider)[0] ?? "";
  return model ? `${provider.name} · ${model}` : provider.name;
}

function updateChips(): void {
  $("#chip-model").textContent = selectedModelLabel();
  const provider = providers.find((item) => item.is_default) ?? providers[0];
  const window = Number(provider?.context_window ?? 128000);
  const chars = messages.reduce((sum, message) => sum + String(message.text || "").length, 0);
  const percent = window > 0 ? Math.min(100, Math.round((chars / 3.2) / window * 100)) : 0;
  const threshold = Number(settings.compactionThresholdPercent ?? 85);
  const contextChip = $("#chip-context");
  contextChip.textContent = `контекст ~${percent}%`;
  contextChip.title = `Заполнение окна · порог автокомпактации ${threshold}%`;
  contextChip.classList.toggle("warn", percent >= threshold);
  $("#chip-plan").classList.toggle("hidden", !planMode);
  $("#btn-plan").classList.toggle("active", planMode);
}

async function refreshProviders(): Promise<void> {
  providers = await invoke<Json[]>("list_providers");
  updateChips();
}

async function refreshMessages(): Promise<void> {
  if (streamingFrame !== null) {
    cancelAnimationFrame(streamingFrame);
    streamingFrame = null;
  }
  if (pendingTextPaintTimer !== null) {
    window.clearTimeout(pendingTextPaintTimer);
    pendingTextPaintTimer = null;
  }
  streamingDirty = { text: false, reasoning: false, tools: false, warning: false };
  lastTextPaint = 0;
  messages = await invoke<Json[]>("list_messages", { limit: MESSAGE_PAGE_SIZE });
  hasOlderMessages = messages.length >= MESSAGE_PAGE_SIZE;
  loadingOlder = false;
  renderThread();
  updateChips();
}

async function loadOlderMessages(): Promise<void> {
  if (loadingOlder || !hasOlderMessages) return;
  const oldestID = messages.reduce<number | null>((minimum, message) => {
    if (String(message.id ?? "").startsWith("local-") || String(message.id ?? "").startsWith("err-")) return minimum;
    const id = Number(message.id);
    if (!Number.isFinite(id)) return minimum;
    return minimum === null || id < minimum ? id : minimum;
  }, null);
  if (oldestID === null) {
    hasOlderMessages = false;
    return;
  }
  loadingOlder = true;
  const previousHeight = thread.scrollHeight;
  const previousTop = thread.scrollTop;
  renderThread(false);
  try {
    const older = await invoke<Json[]>("list_messages", { limit: MESSAGE_PAGE_SIZE, beforeId: oldestID });
    loadingOlder = false;
    const existing = new Set(messages.map((message) => String(message.id)));
    const fresh = older.filter((message) => !existing.has(String(message.id)));
    messages = fresh.concat(messages);
    hasOlderMessages = older.length >= MESSAGE_PAGE_SIZE;
  } catch (error) {
    loadingOlder = false;
    hasOlderMessages = false;
    console.error("load older messages failed", error);
  }
  renderThread(false);
  thread.scrollTop = previousTop + (thread.scrollHeight - previousHeight);
}

async function refreshMemoryStats(): Promise<void> {
  try {
    const stats = await invoke<Json>("memory_stats");
    $("#memory-stats").textContent = `записей ${stats.total} · закреплено ${stats.pinned} · архив ${stats.archived}`;
  } catch { /* database may not be created yet */ }
}

function clampFontSize(value: unknown): number {
  const size = Number(value ?? 14);
  if (!Number.isFinite(size)) return 14;
  return Math.min(20, Math.max(11, Math.round(size)));
}

function applyAppSettings(): void {
  const size = clampFontSize(settings.fontSize);
  settings.fontSize = size;
  document.documentElement.style.setProperty("--chat-fs", `${size}px`);
  if (composer) {
    composer.style.height = "auto";
    composer.style.height = `${Math.min(composer.scrollHeight, 180)}px`;
  }
}

async function persistSettings(): Promise<void> {
  const saved = await invoke<Json>("save_settings", { settings });
  settings = { ...settings, ...saved };
  applyAppSettings();
}

async function saveStyleFromForm(): Promise<void> {
  const style = { ...(settings.style ?? {}) };
  const profanity = document.querySelector<HTMLInputElement>("#style-profanity");
  const manual = document.querySelector<HTMLTextAreaElement>("#style-manual");
  if (profanity) style.profanity_enabled = profanity.checked;
  if (manual) style.manual_card = manual.value;
  settings.style = style;
  await persistSettings();
}

async function saveGeneralFromForm(): Promise<void> {
  const thresholdInput = document.querySelector<HTMLInputElement>("#general-threshold");
  const autopilotInput = document.querySelector<HTMLInputElement>("#general-autopilot");
  const answerInput = document.querySelector<HTMLSelectElement>("#general-answer");
  const fontInput = document.querySelector<HTMLInputElement>("#general-font");
  if (thresholdInput) {
    const threshold = Number(thresholdInput.value);
    settings.compactionThresholdPercent = Number.isFinite(threshold) ? Math.min(100, Math.max(10, threshold)) : 85;
  }
  if (autopilotInput) settings.autopilot = autopilotInput.checked;
  if (answerInput) settings.answerLength = answerInput.value;
  const curationInput = document.querySelector<HTMLInputElement>("#general-memory-curation");
  if (curationInput) settings.memoryCuration = curationInput.checked;
  if (fontInput) settings.fontSize = clampFontSize(fontInput.value);
  await persistSettings();
  updateChips();
}

async function boot(): Promise<void> {
  applyPlatformHints();
  try {
    settings = await invoke<Json>("get_settings");
    applyAppSettings();
    await refreshProviders();
    const status = await invoke<Json>("storage_status");
    if (status.exists) {
      await refreshSubagentTasks();
      await refreshMessages();
    } else {
      renderThread();
    }
    await refreshMemoryStats();
    updateChips();
    if (settings["onboarding.completed"] === false) showOnboarding();
  } catch (error) {
    thread.innerHTML = `<div class="empty">Ошибка запуска: ${escapeHtml(String(error))}</div>`;
  }
}

function showAttachmentNotice(text: string, isError = true): void {
  const target = document.querySelector<HTMLElement>("#attachment-errors");
  if (!target) return;
  if (attachmentNoticeTimer !== null) {
    window.clearTimeout(attachmentNoticeTimer);
    attachmentNoticeTimer = null;
  }
  if (!text) {
    target.classList.add("hidden");
    target.textContent = "";
    return;
  }
  target.textContent = text;
  target.classList.toggle("error", isError);
  target.classList.remove("hidden");
  attachmentNoticeTimer = window.setTimeout(() => {
    attachmentNoticeTimer = null;
    target.classList.add("hidden");
    target.textContent = "";
  }, 6000);
}

function renderPendingAttachments(): void {
  const strip = document.querySelector<HTMLElement>("#attachments-strip");
  if (!strip) return;
  if (pendingAttachments.length === 0) {
    strip.classList.add("hidden");
    strip.innerHTML = "";
    updateComposerSendState();
    return;
  }
  strip.classList.remove("hidden");
  strip.innerHTML = pendingAttachments.map((attachment, index) => {
    const size = attachment.kind === "folder" ? attachment.path : formatBytes(attachment.byteCount);
    const title = attachment.kind === "folder"
      ? attachment.path
      : `${attachment.name}${size ? ` · ${size}` : ""}`;
    const thumb = attachment.kind === "image"
      ? `<img class="att-chip-thumb" data-image-preview="${escapeHtml(attachment.path)}" data-preview-max="80" alt="" />`
      : "";
    return `<div class="attachment-chip" data-attachment-index="${index}" data-kind="${escapeHtml(attachment.kind)}" title="${escapeHtml(title)}">
      <span class="att-chip-icon">${attachmentIcon(attachment.kind)}</span>
      ${thumb}
      <span class="att-chip-body">
        <span class="att-chip-name">${escapeHtml(attachment.name)}</span>
        <span class="att-chip-meta">${escapeHtml(size)}</span>
      </span>
      <button type="button" class="att-chip-remove" data-attachment-remove="${index}" title="Убрать вложение" aria-label="Убрать вложение">✕</button>
    </div>`;
  }).join("");
  hydrateImagePreviews(strip);
  updateComposerSendState();
}

function setDropActive(active: boolean): void {
  document.querySelector("#drop-overlay")?.classList.toggle("hidden", !active);
  document.querySelector(".win")?.classList.toggle("drag-active", active);
}

async function addDroppedPaths(paths: string[]): Promise<void> {
  const unique = Array.from(new Set(paths.map((path) => path.trim()).filter(Boolean)));
  if (unique.length === 0) return;
  const results = await Promise.allSettled(
    unique.map((path) => invoke<ChatAttachment>("inspect_attachment", { path }))
  );
  const errors: string[] = [];
  let added = 0;
  for (const result of results) {
    if (result.status === "rejected") {
      errors.push(String(result.reason));
      continue;
    }
    const attachment = result.value;
    if (pendingAttachments.some((item) => item.path === attachment.path && item.kind === attachment.kind)) continue;
    pendingAttachments.push(attachment);
    added += 1;
  }
  if (added > 0) {
    showAttachmentNotice("");
    renderPendingAttachments();
  }
  if (errors.length > 0) showAttachmentNotice(errors.join(" · "));
}

async function refreshSubagentTasks(): Promise<void> {
  try {
    const tasks = await invoke<Json[]>("list_subagent_tasks");
    subagentTasks = new Map(tasks.map((task) => [String(task.id), task]));
    renderSubagentStrip();
  } catch (error) {
    console.error("list_subagent_tasks", error);
  }
}

function renderSubagentStrip(): void {
  const strip = document.querySelector<HTMLElement>("#subagent-strip");
  if (!strip) return;
  const running = Array.from(subagentTasks.values()).filter((task) => String(task.status) === "running");
  if (running.length === 0) {
    strip.classList.add("hidden");
    strip.innerHTML = "";
    return;
  }
  strip.classList.remove("hidden");
  strip.innerHTML = running.map((task) => {
    const id = String(task.id);
    const activity = subagentActivity.get(id) ?? "";
    const label = taskSummary(task) || "задача";
    return `<div class="subagent-chip" data-task-id="${escapeHtml(id)}" title="${escapeHtml(`${label}${activity ? ` · ${activity}` : ""}`)}">
      <span class="pulse"></span>
      <span class="subagent-chip-label">${escapeHtml(label)}</span>
      <span class="subagent-chip-activity">${escapeHtml(activity || "идёт")}</span>
      <button type="button" class="subagent-stop" data-abort-task="${escapeHtml(id)}" title="Остановить задачу" aria-label="Остановить задачу">✕</button>
    </div>`;
  }).join("");
}

function updateSubagentDom(): void {
  document.querySelectorAll<HTMLElement>("[data-task-status]").forEach((element) => {
    const id = element.dataset.taskStatus ?? "";
    const status = String(subagentTasks.get(id)?.status ?? "complete");
    element.textContent = taskStatusLabel(status);
    element.className = `task-status ${taskStatusClass(status)}`;
  });
  document.querySelectorAll<HTMLElement>("[data-task-summary]").forEach((element) => {
    const id = element.dataset.taskSummary ?? "";
    element.textContent = taskSummary(subagentTasks.get(id)) || "…";
  });
  document.querySelectorAll<HTMLElement>(".subagent-task-card").forEach((card) => {
    const id = card.dataset.taskId ?? "";
    const running = String(subagentTasks.get(id)?.status ?? "complete") === "running";
    const stop = card.querySelector<HTMLElement>(".task-stop");
    if (running && !stop) {
      const head = card.querySelector<HTMLElement>(".subagent-task-head");
      if (head) {
        const button = document.createElement("button");
        button.type = "button";
        button.className = "task-stop";
        button.dataset.abortTask = id;
        button.title = "Остановить задачу";
        button.setAttribute("aria-label", "Остановить задачу");
        button.textContent = "■";
        head.appendChild(button);
      }
    } else if (!running && stop) {
      stop.remove();
    }
  });
}

function handleSubagentEvent(payload: Json): void {
  const type = String(payload.type ?? "");
  if (type === "progress") {
    const id = String(payload.task_id ?? "");
    if (id) {
      subagentActivity.set(id, String(payload.activity ?? ""));
      renderSubagentStrip();
    }
    return;
  }
  const task = payload.task as Json | undefined;
  if (task?.id) {
    const id = String(task.id);
    subagentTasks.set(id, task);
    if (String(task.status) !== "running") subagentActivity.delete(id);
  }
  if (type === "completed") {
    const report = payload.report as Json | undefined;
    if (report) {
      const reportId = String(report.id ?? "");
      if (!reportId || !messages.some((message) => String(message.id) === reportId)) {
        messages.push(report);
        const wasStick = stickToBottom;
        const previousTop = thread.scrollTop;
        renderThread(false);
        if (wasStick) {
          thread.scrollTop = thread.scrollHeight;
          stickToBottom = true;
        } else {
          thread.scrollTop = previousTop;
        }
      }
    }
  }
  renderSubagentStrip();
  updateSubagentDom();
}

function setSubagentMode(active: boolean): void {
  subagentMode = active;
  btnNewTask.classList.toggle("active", active);
  composerBox?.classList.toggle("subagent-mode", active);
  document.querySelector("#subagent-hint")?.classList.toggle("hidden", !active);
  composer.placeholder = active ? "Опиши задачу для субагента…" : "Напиши сообщение…";
  btnSend.title = active ? "Запустить субагента" : "Отправить (↵)";
  if (active) {
    slashHints.classList.add("hidden");
    composer.focus();
  }
}

async function sendSubagentTask(): Promise<void> {
  const text = composer.value.trim();
  const attachments = pendingAttachments.slice();
  if (!text && attachments.length === 0) return;
  composer.value = "";
  pendingAttachments = [];
  composer.style.height = "auto";
  slashHints.classList.add("hidden");
  renderPendingAttachments();
  setSubagentMode(false);
  updateComposerSendState();
  try {
    const spawned = await invoke<Json>("spawn_subagent_task", { request: { text, attachments } });
    const task = spawned.task as Json | undefined;
    const message = spawned.message as Json | undefined;
    if (task?.id) subagentTasks.set(String(task.id), task);
    if (message) messages.push(message);
    renderSubagentStrip();
    renderThread();
    composer.focus();
  } catch (error) {
    composer.value = text;
    pendingAttachments = attachments;
    renderPendingAttachments();
    setSubagentMode(true);
    showAttachmentNotice(`Не удалось запустить задачу: ${String(error)}`);
  }
}

function renderQueue(): void {
  const strip = document.querySelector<HTMLElement>("#queue-strip");
  if (!strip) return;
  if (messageQueue.length === 0) {
    strip.classList.add("hidden");
    strip.innerHTML = "";
    return;
  }
  strip.classList.remove("hidden");
  strip.innerHTML = `<span class="queue-title">В очереди:</span>` + messageQueue.map((item, index) => {
    const label = item.text || "вложение";
    const extra = item.attachments.length > 0 ? ` · +${item.attachments.length}` : "";
    return `<span class="queue-chip"><span class="text" title="${escapeHtml(label)}">${escapeHtml(label)}${extra}</span><button type="button" data-queue-remove="${index}" title="Убрать из очереди">✕</button></span>`;
  }).join("");
}

function updateComposerSendState(): void {
  btnSend.disabled = !composer.value.trim() && pendingAttachments.length === 0;
}

async function sendMessage(): Promise<void> {
  if (subagentMode) {
    await sendSubagentTask();
    return;
  }
  const text = composer.value.trim();
  const attachments = pendingAttachments.slice();
  if (!text && attachments.length === 0) return;
  composer.value = "";
  pendingAttachments = [];
  composer.style.height = "auto";
  slashHints.classList.add("hidden");
  renderPendingAttachments();
  updateComposerSendState();
  if (streaming) {
    // Enter while the previous answer is still being generated: keep the message
    // in the queue and send it as soon as the current turn finishes.
    messageQueue.push({ text, plan: planMode, attachments });
    renderQueue();
    composer.focus();
    return;
  }
  await sendNow({ text, plan: planMode, attachments });
  await drainMessageQueue();
}

async function drainMessageQueue(): Promise<void> {
  while (!streaming && messageQueue.length > 0) {
    const next = messageQueue.shift();
    if (!next) break;
    renderQueue();
    await sendNow(next);
  }
}

async function sendNow(item: QueuedMessage): Promise<void> {
  const text = item.text;
  const attachments = item.attachments ?? [];
  streaming = true;
  currentStream = { reasoning: "", blocks: [], warning: "" };
  streamingDirty = { text: false, reasoning: false, tools: false, warning: false };
  lastTextPaint = 0;
  if (pendingTextPaintTimer !== null) {
    window.clearTimeout(pendingTextPaintTimer);
    pendingTextPaintTimer = null;
  }
  btnSend.classList.remove("hidden");
  btnStop.disabled = false;
  btnStop.classList.remove("hidden");
  messages.push({
    id: `local-${Date.now()}`,
    role: "user",
    text,
    attachments: attachments.length > 0 ? JSON.stringify(attachments) : null,
  });
  stickToBottom = true;
  renderThread();
  try {
    await invoke("send_chat", { request: { text, plan: item.plan, attachments } });
    streaming = false;
    currentStream = null;
    await refreshMessages();
    await refreshMemoryStats();
  } catch (error) {
    streaming = false;
    currentStream = null;
    messages.push({ id: `err-${Date.now()}`, role: "assistant", text: `Ошибка: ${String(error)}` });
    await refreshMessages();
  } finally {
    streaming = false;
    currentStream = null;
    btnSend.classList.remove("hidden");
    btnStop.classList.add("hidden");
    btnStop.disabled = false;
    updateComposerSendState();
    updateChips();
  }
}

async function stopGeneration(): Promise<void> {
  if (!streaming) return;
  btnStop.disabled = true;
  messageQueue.length = 0;
  askQueue = [];
  currentAsk = null;
  $("#ask-overlay").classList.add("hidden");
  renderQueue();
  await invoke("abort_chat").catch(() => undefined);
}

function trimEndChars(text: string, count: number): string {
  if (count <= 0 || !text) return text;
  const chars = Array.from(text);
  if (count >= chars.length) return "";
  return chars.slice(0, chars.length - count).join("");
}

function retractStream(stream: { reasoning: string; blocks: StreamBlock[] }, textChars: number, reasoningChars: number): void {
  let remaining = textChars;
  for (let index = stream.blocks.length - 1; index >= 0 && remaining > 0; index -= 1) {
    const block = stream.blocks[index];
    if (block.kind !== "text") continue;
    const chars = Array.from(block.text);
    if (remaining >= chars.length) {
      remaining -= chars.length;
      block.text = "";
    } else {
      block.text = chars.slice(0, chars.length - remaining).join("");
      remaining = 0;
    }
  }
  while (stream.blocks.length > 0) {
    const last = stream.blocks[stream.blocks.length - 1];
    if (last.kind === "text" && last.text === "") stream.blocks.pop();
    else break;
  }
  if (reasoningChars > 0) stream.reasoning = trimEndChars(stream.reasoning, reasoningChars);
}

function showNextAsk(): void {
  currentAsk = askQueue.shift() ?? null;
  const overlay = $("#ask-overlay");
  if (!currentAsk) {
    overlay.classList.add("hidden");
    return;
  }
  renderAsk(currentAsk);
  overlay.classList.remove("hidden");
}

function renderAsk(request: Json): void {
  $("#ask-header").textContent = String(request.header || "Уточнение");
  const body = $("#ask-body");
  const options: Json[] = Array.isArray(request.options) ? [...request.options] : [];
  options.sort((a, b) => Number(Boolean(b.recommended)) - Number(Boolean(a.recommended)));
  const multiple = Boolean(request.multiple);
  const allowCustom = Boolean(request.allow_custom) || options.length === 0;
  let html = `<div class="ask-question">${escapeHtml(String(request.question || ""))}</div>`;
  if (options.length > 0) {
    html += `<div class="ask-options">${options.map((option) => {
      const label = String(option.label ?? "");
      const recommended = Boolean(option.recommended);
      return `<label class="ask-option ${recommended ? "selected" : ""}">
        <input type="${multiple ? "checkbox" : "radio"}" name="ask-option" value="${escapeHtml(label)}" ${recommended ? "checked" : ""} />
        <span><span>${escapeHtml(label)}${recommended ? " · рекомендуется" : ""}</span>${option.description ? `<div class="desc">${escapeHtml(String(option.description))}</div>` : ""}</span>
      </label>`;
    }).join("")}</div>`;
  }
  if (allowCustom) {
    html += `<div class="field"><textarea class="ask-text" id="ask-text" placeholder="Свой ответ…"></textarea></div>`;
  }
  html += `<div class="row"><button class="btn primary" id="ask-submit">Ответить</button><span class="muted" id="ask-error"></span></div>`;
  body.innerHTML = html;
  body.querySelectorAll<HTMLInputElement>("input[name='ask-option']").forEach((input) => {
    input.addEventListener("change", () => {
      if (multiple) return;
      body.querySelectorAll<HTMLElement>(".ask-option").forEach((row) => {
        const rowInput = row.querySelector<HTMLInputElement>("input");
        row.classList.toggle("selected", Boolean(rowInput?.checked));
      });
    });
  });
  const submit = $("#ask-submit");
  submit.addEventListener("click", async () => {
    const selected = Array.from(body.querySelectorAll<HTMLInputElement>("input[name='ask-option']:checked"))
      .map((input) => input.value);
    const textInput = body.querySelector<HTMLTextAreaElement>("#ask-text");
    const text = textInput?.value.trim() ?? "";
    if (selected.length === 0 && !text) {
      const error = body.querySelector<HTMLElement>("#ask-error");
      if (error) error.textContent = "Выбери вариант или напиши ответ.";
      return;
    }
    if (!currentAsk) return;
    const id = String(currentAsk.id);
    submit.setAttribute("disabled", "disabled");
    try {
      await invoke("answer_ask", { id, answer: { selected, text } });
      await showNextAsk();
    } catch (error) {
      submit.removeAttribute("disabled");
      const target = body.querySelector<HTMLElement>("#ask-error");
      if (target) target.textContent = String(error);
    }
  });
}

async function cancelAsk(): Promise<void> {
  if (!currentAsk) return;
  const id = String(currentAsk.id);
  await invoke("answer_ask", { id, answer: { cancelled: true } }).catch(() => undefined);
  await showNextAsk();
}

function openSettings(tab = settingsTab): void {
  settingsTab = tab;
  editingProvider = null;
  settingsOverlay.classList.remove("hidden");
  document.querySelectorAll<HTMLElement>("#settings-tabs button").forEach((button) => {
    button.classList.toggle("active", button.dataset.tab === tab);
  });
  void renderSettings();
}

function closeSettings(): void {
  settingsOverlay.classList.add("hidden");
  editingProvider = null;
}

async function renderSettings(): Promise<void> {
  const body = $("#settings-body");
  if (settingsTab === "providers") {
    await refreshProviders();
    const modelChoices: { provider: Json; model: string }[] = [];
    for (const provider of providers) {
      const models = providerModels(provider);
      if (provider.default_model && !models.includes(provider.default_model)) models.unshift(provider.default_model);
      for (const model of models) modelChoices.push({ provider, model });
    }
    let html = `<div class="section"><h3>Модели</h3>`;
    if (modelChoices.length === 0) {
      html += `<div class="muted">Сначала добавь провайдера и загрузи его модели.</div>`;
    } else {
      html += `<div class="model-list">`;
      for (const choice of modelChoices) {
        const raw = `${choice.provider.id}\u001F${choice.model}`;
        const selected = settings.selectedMainModel === raw;
        html += `<div class="model-row ${selected ? "selected" : ""}" data-action="select-main" data-id="${choice.provider.id}" data-model="${escapeHtml(choice.model)}">
          <span class="radio">${selected ? "◉" : "○"}</span><span class="mono">${escapeHtml(choice.model)}</span>
          <span class="muted">${escapeHtml(choice.provider.name)}</span></div>`;
      }
      html += `</div>`;
    }
    html += `</div>`;
    html += `<div class="section"><h3>Провайдеры</h3>`;
    if (providers.length === 0) html += `<div class="muted">Провайдеров нет. Добавь OpenAI-совместимый endpoint.</div>`;
    for (const provider of providers) {
      const count = providerModels(provider).length;
      html += `<div class="provider-row"><div class="row">
        <span class="name">${escapeHtml(provider.name)}</span>
        ${provider.is_default ? `<span class="muted">по умолчанию</span>` : ""}
        <span class="spacer" style="flex:1"></span>
        <button class="btn small" data-action="edit-provider" data-id="${provider.id}">Изменить</button>
        <button class="btn small" data-action="default-provider" data-id="${provider.id}">По умолчанию</button>
        <button class="btn small danger" data-action="delete-provider" data-id="${provider.id}">Удалить</button>
      </div><div class="muted">${escapeHtml(provider.base_url)} · ${count} моделей · ${escapeHtml(provider.default_model ?? "—")}</div></div>`;
    }
    html += `<div class="row"><button class="btn primary" data-action="new-provider">Добавить провайдера</button></div></div>`;
    html += renderProviderEditor();
    body.innerHTML = html;
  } else if (settingsTab === "data") {
    const [status, stats, secretList, scheduleList] = await Promise.all([
      invoke<Json>("storage_status"),
      invoke<Json>("memory_stats"),
      invoke<Json[]>("list_secrets").catch(() => []),
      invoke<Json[]>("list_schedules").catch(() => []),
    ]);
    secrets = secretList;
    schedules = scheduleList;
    body.innerHTML = `<div class="section"><h3>База данных</h3><div class="kv">
      <span class="k">Файл</span><span>${escapeHtml(status.database_path ?? "")}</span>
      <span class="k">Папка данных</span><span>${escapeHtml(status.data_dir ?? "")}</span>
      <span class="k">Состояние</span><span>${status.exists ? `открыта · схема v${status.schema_version} · таблиц ${status.tables}` : "ещё не создана"}</span>
      <span class="k">Память</span><span>${stats.total} записей · закреплено ${stats.pinned} · архив ${stats.archived} · tombstone ${stats.tombstones}</span>
    </div><div class="muted">Swift-версия и порт читают один и тот же файл; резервные копии и восстановление — через backup-слой.</div></div>
    <div class="section"><h3>Секреты (${secrets.length})</h3>
      <div class="row"><input class="inline-input" id="secret-alias" placeholder="alias" /><input class="inline-input" id="secret-value" type="password" placeholder="значение" /><button class="btn small" data-action="save-secret">Сохранить</button></div>
      ${secrets.map((item) => `<div class="provider-row"><div class="row"><strong>${escapeHtml(item.alias)}</strong><span class="muted">${escapeHtml(item.masked)}</span><span class="spacer" style="flex:1"></span><button class="btn small danger" data-action="delete-secret" data-alias="${escapeHtml(item.alias)}">Удалить</button></div><div class="muted">${escapeHtml(item.note ?? "")}</div></div>`).join("")}
    </div>
    <div class="section"><h3>Расписания (${schedules.length})</h3>
      ${schedules.map((item) => `<div class="provider-row"><div class="row"><strong>${escapeHtml(item.title)}</strong><span class="muted">каждые ${item.interval_minutes} мин · ${escapeHtml(item.next_run_at)}</span></div><div class="muted">${escapeHtml(item.prompt)}</div></div>`).join("") || `<div class="muted">Расписаний нет.</div>`}
    </div>`;
  } else if (settingsTab === "style") {
    const style = settings.style ?? { mode: "auto", profanity_enabled: true, manual_card: "", card: "" };
    body.innerHTML = `<div class="section"><h3>Стиль речи</h3>
      <div class="row">${["auto", "neutral", "manual"].map((mode) => `<button class="btn small ${style.mode === mode ? "primary" : ""}" data-action="style-mode" data-mode="${mode}">${mode === "auto" ? "Авто" : mode === "neutral" ? "Нейтрально" : "Вручную"}</button>`).join("")}</div>
      <div class="muted" style="margin-top:8px">Форма только: факты, безопасность и инструменты всегда выше стиля.</div>
      <div class="field" style="margin-top:14px"><label><input type="checkbox" id="style-profanity" ${style.profanity_enabled ? "checked" : ""} /> Разрешить крепкие выражения из профиля</label></div>
      <div class="field"><label>Карточка стиля вручную (режим «Вручную»)</label><textarea id="style-manual" rows="4">${escapeHtml(style.manual_card ?? "")}</textarea></div>
      <div class="field"><label>Автокарточка (из сообщений)</label><input class="inline-input" value="${escapeHtml(style.card ?? "")}" disabled /></div>
      <div class="row"><button class="btn primary" data-action="save-style">Сохранить стиль</button></div>
      <div class="muted" style="margin-top:8px">Наблюдений: ${style.samples ?? 0}; блок в промпте ограничен 360 символами.</div>
    </div>`;
  } else {
    body.innerHTML = `<div class="section"><h3>Основные</h3>
      <div class="field"><label>Порог автокомпактации, % окна</label><input class="inline-input" type="number" min="10" max="100" id="general-threshold" value="${Number(settings.compactionThresholdPercent ?? 85)}" /></div>
      <div class="field"><label><input type="checkbox" id="general-autopilot" ${settings.autopilot ? "checked" : ""} /> Автопилот</label></div>
      <div class="field"><label><input type="checkbox" id="general-memory-curation" ${settings.memoryCuration !== false ? "checked" : ""} /> Автосводка памяти и решений проекта</label></div>
      <div class="field"><label>Длина ответов</label><select id="general-answer" class="inline-input">
        ${[["short", "Кратко"], ["balanced", "По задаче"], ["detailed", "Подробно"]].map(([value, label]) => `<option value="${value}" ${(settings.answerLength ?? "balanced") === value ? "selected" : ""}>${label}</option>`).join("")}
      </select></div>
      <div class="field"><label>Размер шрифта чата (11–20)</label><input class="inline-input" type="number" min="11" max="20" step="1" id="general-font" value="${clampFontSize(settings.fontSize)}" /></div>
      <div class="field"><label>Стрим-провайдер</label><div class="muted">${providers.length} подключений · основная модель: ${escapeHtml(selectedModelLabel())}</div></div>
      <div class="row"><button class="btn primary" data-action="save-general">Сохранить</button><button class="btn" data-action="restart-onboarding">Повторить онбординг</button></div>
    </div>`;
  }
}

function renderProviderEditor(): string {
  if (!editingProvider) return "";
  const provider = editingProvider;
  const models = providerModels(provider);
  return `<div class="section"><h3>${provider._new ? "Новый провайдер" : "Редактирование"}</h3>
    <div class="field"><label>Название</label><input class="inline-input" id="edit-name" value="${escapeHtml(provider.name ?? "")}" /></div>
    <div class="field"><label>Base URL</label><input class="inline-input" id="edit-url" placeholder="https://api.example.com/v1" value="${escapeHtml(provider.base_url ?? "")}" /></div>
    <div class="field"><label>Токен ${provider._new ? "" : "(пусто — оставить текущий)"}</label><input class="inline-input" id="edit-key" type="password" value="" /></div>
    <div class="row"><button class="btn" data-action="fetch-models">${provider._fetching ? "Загружаю…" : "Проверить и загрузить модели"}</button>
      <span class="muted">${escapeHtml(provider._message ?? "")}</span></div>
    <div class="field" style="margin-top:12px"><label>Модель по умолчанию ${models.length ? `(${models.length})` : ""}</label>
      ${models.length ? `<div class="model-list">${models.map((model) => `<div class="model-row ${provider.default_model === model ? "selected" : ""}" data-action="pick-model" data-model="${escapeHtml(model)}"><span class="radio">${provider.default_model === model ? "◉" : "○"}</span><span class="mono">${escapeHtml(model)}</span></div>`).join("")}</div>` : `<input class="inline-input" id="edit-model" value="${escapeHtml(provider.default_model ?? "")}" placeholder="Имя модели" /><div class="muted">Можно ввести вручную или загрузить список кнопкой выше.</div>`}
    </div>
    <div class="field"><label>Окно контекста</label><input class="inline-input" id="edit-window" type="number" value="${Number(provider.context_window ?? 128000)}" /></div>
    <div class="field"><label>Уровень размышлений</label><select id="edit-reasoning">${["off", "minimal", "medium", "maximum"].map((level) => `<option value="${level}" ${provider.reasoning_level === level ? "selected" : ""}>${level}</option>`).join("")}</select></div>
    <div class="field"><label>Температура</label><input id="edit-temp" type="range" min="0" max="2" step="0.05" value="${Number(provider.temperature ?? 0.2)}" /></div>
    <div class="row"><button class="btn primary" data-action="save-provider">Сохранить</button><button class="btn" data-action="cancel-provider">Отмена</button></div>
  </div>`;
}

function collectProviderEditor(): Json | null {
  if (!editingProvider) return null;
  const provider = { ...editingProvider };
  provider.name = $<HTMLInputElement>("#edit-name").value;
  provider.base_url = $<HTMLInputElement>("#edit-url").value;
  const key = $<HTMLInputElement>("#edit-key").value;
  if (key) provider.api_key = key;
  const manualModel = document.querySelector<HTMLInputElement>("#edit-model");
  if (manualModel) provider.default_model = manualModel.value;
  provider.context_window = Number($<HTMLInputElement>("#edit-window").value);
  provider.reasoning_level = $<HTMLSelectElement>("#edit-reasoning").value;
  provider.temperature = Number($<HTMLInputElement>("#edit-temp").value);
  delete provider._new; delete provider._message; delete provider._fetching;
  return provider;
}

async function handleSettingsClick(event: Event): Promise<void> {
  const target = (event.target as HTMLElement).closest<HTMLElement>("[data-action]");
  if (!target) return;
  const action = target.dataset.action;
  if (action === "new-provider") {
    const now = new Date().toISOString();
    editingProvider = {
      id: crypto.randomUUID(), name: "", kind: "openai_compatible", base_url: "", auth_kind: "bearer",
      auth_header: null, api_key: "", models_json: "[]", default_model: null, cheap_model: null,
      embed_model: null, headers_json: null, context_window: 128000, input_price: null,
      output_price: null, enabled: true, is_default: false, health: "unknown", last_check_at: null,
      created_at: now, updated_at: now, reasoning_level: "off", temperature: 0.2,
      subagent_model: null, capabilities_json: null, _new: true,
    };
    await renderSettings();
  } else if (action === "edit-provider") {
    const provider = providers.find((item) => item.id === target.dataset.id);
    editingProvider = provider ? { ...provider } : null;
    await renderSettings();
  } else if (action === "cancel-provider") {
    editingProvider = null;
    await renderSettings();
  } else if (action === "pick-model") {
    if (editingProvider) editingProvider.default_model = target.dataset.model;
    await renderSettings();
  } else if (action === "fetch-models") {
    const provider = collectProviderEditor();
    if (!provider) return;
    provider._message = "";
    if (!provider.id || !providers.some((item) => item.id === provider.id)) {
      provider._message = "Сначала сохрани провайдера, затем загрузи модели.";
      editingProvider = provider;
      await renderSettings();
      return;
    }
    provider._fetching = true;
    editingProvider = provider;
    await renderSettings();
    try {
      const models = await invoke<string[]>("fetch_models", { providerId: provider.id });
      const updated = await invoke<Json[]>("list_providers");
      const fresh = updated.find((item) => item.id === provider.id);
      editingProvider = fresh ? { ...fresh, _message: `Найдено моделей: ${models.length}` } : provider;
      await refreshProviders();
    } catch (error) {
      editingProvider = { ...provider, _fetching: false, _message: String(error) };
    }
    await renderSettings();
  } else if (action === "save-provider") {
    const provider = collectProviderEditor();
    if (!provider) return;
    try {
      await invoke("save_provider", { provider });
      editingProvider = null;
      await refreshProviders();
      await renderSettings();
    } catch (error) {
      provider._message = String(error);
      editingProvider = provider;
      await renderSettings();
    }
  } else if (action === "delete-provider") {
    await invoke("delete_provider", { id: target.dataset.id });
    await refreshProviders();
    await renderSettings();
  } else if (action === "default-provider") {
    await invoke("set_default_provider", { id: target.dataset.id });
    await refreshProviders();
    await renderSettings();
  } else if (action === "select-main") {
    settings.selectedMainModel = `${target.dataset.id}\u001F${target.dataset.model}`;
    await persistSettings();
    updateChips();
    await renderSettings();
  } else if (action === "save-style") {
    await saveStyleFromForm();
    await renderSettings();
  } else if (action === "style-mode") {
    settings.style = { ...(settings.style ?? {}), mode: target.dataset.mode };
    await persistSettings();
    await renderSettings();
  } else if (action === "save-general") {
    await saveGeneralFromForm();
    await renderSettings();
  } else if (action === "restart-onboarding") {
    settings["onboarding.completed"] = false;
    await persistSettings();
    closeSettings();
    showOnboarding();
  } else if (action === "save-secret") {
    const alias = $<HTMLInputElement>("#secret-alias").value.trim();
    const value = $<HTMLInputElement>("#secret-value").value;
    if (alias && value) {
      await invoke("save_secret", { alias, value });
      await renderSettings();
    }
  } else if (action === "delete-secret") {
    await invoke("delete_secret", { alias: target.dataset.alias });
    await renderSettings();
  }
}

async function openMemory(): Promise<void> {
  memoryOverlay.classList.remove("hidden");
  await refreshMemoryStats();
  await renderMemoryList();
}

async function renderMemoryList(query = ""): Promise<void> {
  const list = $("#memory-list");
  try {
    if (query.trim()) {
      const hits = await invoke<Json[]>("search_memories", { query, limit: 50 });
      list.innerHTML = hits.map((hit) => `<div class="memory-item"><span class="area">${escapeHtml(hit.item.area)} · #${hit.item.id}</span>
        <div class="content">${escapeHtml(hit.item.content)}<div class="meta">score ${Number(hit.score).toFixed(3)} · ${hit.item.pinned ? "📌 " : ""}${escapeHtml(hit.item.trust)}</div></div>
        <button class="btn small danger" data-memory-del="${hit.item.id}">Удалить</button></div>`).join("") || `<div class="muted">Ничего не найдено.</div>`;
    } else {
      const items = await invoke<Json[]>("list_memories", { includeArchived: true });
      list.innerHTML = items.map((item) => `<div class="memory-item"><span class="area">${escapeHtml(item.area)} · #${item.id}</span>
        <div class="content">${escapeHtml(item.content)}<div class="meta">${item.pinned ? "📌 · " : ""}${escapeHtml(item.trust)} · hits ${item.hits}${item.archived ? " · архив" : ""}${item.local_only ? " · local" : ""}</div></div>
        <button class="btn small danger" data-memory-del="${item.id}">Удалить</button></div>`).join("") || `<div class="muted">Память пуста.</div>`;
    }
  } catch (error) {
    list.innerHTML = `<div class="alert error">${escapeHtml(String(error))}</div>`;
  }
}

async function refreshOllamaStatus(): Promise<void> {
  const target = document.querySelector<HTMLElement>("#ollama-status");
  if (!target) return;
  target.textContent = "Проверяю Ollama…";
  try {
    const status = await invoke<Json>("ollama_status");
    if (status.available && status.has_model) {
      target.innerHTML = `<span style="color:var(--ok)">●</span> Ollama работает: ${escapeHtml(status.endpoint)} · модель <code>${escapeHtml(status.model)}</code> найдена.`;
    } else if (status.available) {
      target.innerHTML = `<span style="color:var(--bad)">●</span> Ollama запущена (${escapeHtml(status.endpoint)}), но модели <code>${escapeHtml(status.model)}</code> нет.<br>Выполни в терминале: <code>ollama pull embeddinggemma</code>`;
    } else {
      target.innerHTML = `<span style="color:var(--bad)">●</span> Ollama не отвечает на <code>${escapeHtml(status.endpoint)}</code>.<br>Установи её отдельно, запусти и скачай модель: <code>ollama pull embeddinggemma</code><br><span class="muted">Без Ollama чат работает, но поиск по памяти останется только по точным словам.</span>`;
    }
  } catch (error) {
    target.textContent = `Не удалось проверить Ollama: ${String(error)}`;
  }
}

function showOnboarding(): void {
  const overlay = $("#onboarding-overlay");
  overlay.classList.remove("hidden");
  const steps: { title: string; html: string }[] = [
    {
      title: "HARNES-S",
      html: `<p>Один чат, одна память. Порт на Tauri 2 читает ту же базу, что и Swift-версия.</p>`,
    },
    {
      title: "Что уходит модели",
      html: `<p>В запрос уходят только выбранные записи памяти, последние сообщения и результаты инструментов этого хода. Память и история лежат локально.</p>`,
    },
    {
      title: "Ollama для поиска по памяти",
      html: `<p><strong>Ollama нужно установить отдельно</strong> — она не входит в HARNES-S и работает как локальный сервис на твоей машине.</p>
        <p>Она нужна для <strong>семантического поиска по памяти</strong>: Ollama считает эмбеддинги модели <code>embeddinggemma</code> (768 чисел), по которым агент находит факты по смыслу, а не только по точным словам. Это происходит локально, без облака и без ключей.</p>
        <p>Установи Ollama с <code>ollama.com/download</code>, запусти её и скачай модель один раз:</p>
        <pre><code>ollama pull embeddinggemma
ollama serve</code></pre>
        <div class="alert" id="ollama-status">Проверяю Ollama…</div>
        <div class="row"><button class="btn small" id="ollama-recheck">Проверить ещё раз</button><span class="muted">Без Ollama чат и остальные инструменты работают; поиск по памяти будет только текстовым (FTS).</span></div>`,
    },
    {
      title: "Провайдер",
      html: `<p>Добавь OpenAI-совместимый endpoint и выбери основную модель в настройках. Ollama-провайдер для чата — по желанию, если хочешь локальную модель.</p>`,
    },
  ];
  let index = 0;
  const render = () => {
    const step = steps[index];
    $("#onboarding-body").innerHTML = `<h2>${step.title}</h2>${step.html}<div class="row" style="margin-top:18px">
      ${index > 0 ? `<button class="btn" id="onboard-prev">Назад</button>` : ""}
      <button class="btn primary" id="onboard-next">${index === steps.length - 1 ? "Начать" : "Дальше"}</button></div>`;
    $("#onboard-prev")?.addEventListener("click", () => { index -= 1; render(); });
    $("#onboard-next")!.addEventListener("click", async () => {
      if (index < steps.length - 1) { index += 1; render(); return; }
      settings["onboarding.completed"] = true;
      await persistSettings().catch(() => undefined);
      overlay.classList.add("hidden");
    });
    if (index === 2) {
      $("#ollama-recheck")?.addEventListener("click", () => void refreshOllamaStatus());
      void refreshOllamaStatus();
    }
  };
  render();
}

function openPalette(): void {
  paletteOverlay.classList.remove("hidden");
  paletteInput.value = "";
  paletteIndex = 0;
  renderPalette();
  paletteInput.focus();
}

function renderPalette(): void {
  const query = paletteInput.value.toLowerCase();
  paletteItems = PALETTE.filter((item) => item.title.toLowerCase().includes(query));
  paletteIndex = Math.min(paletteIndex, Math.max(paletteItems.length - 1, 0));
  $("#palette-list").innerHTML = paletteItems.map((item, index) => `<div class="palette-item ${index === paletteIndex ? "active" : ""}" data-index="${index}">
    <span>${escapeHtml(item.title)}</span><span class="hint">${escapeHtml(item.hint ?? "")}</span></div>`).join("") || `<div class="muted" style="padding:10px">Ничего не найдено</div>`;
  document.querySelectorAll<HTMLElement>(".palette-item").forEach((element) => {
    element.addEventListener("click", () => executePalette(Number(element.dataset.index)));
  });
}

function executePalette(index: number): void {
  const item = paletteItems[index];
  if (!item) return;
  paletteOverlay.classList.add("hidden");
  if (item.command) {
    composer.value = item.command;
    composer.focus();
    return;
  }
  if (item.action === "subagent") setSubagentMode(!subagentMode);
  if (item.action === "memory") void openMemory();
  if (item.action === "settings") openSettings();
  if (item.action === "plan") togglePlan();
  if (item.action === "clear") { messages = []; hasOlderMessages = false; renderThread(); }
  if (item.action === "stop") void stopGeneration();
}

function togglePlan(): void {
  planMode = !planMode;
  updateChips();
}

function openSearch(): void {
  searchBar.classList.remove("hidden");
  $<HTMLInputElement>("#search-input").focus();
  $<HTMLInputElement>("#search-input").select();
}

function performSearch(): void {
  const query = $<HTMLInputElement>("#search-input").value.trim().toLowerCase();
  searchMatches = [];
  searchIndex = 0;
  if (query) {
    thread.querySelectorAll<HTMLElement>(".msg").forEach((element) => {
      if ((element.textContent ?? "").toLowerCase().includes(query)) searchMatches.push(element);
    });
  }
  $("#search-count").textContent = `${searchMatches.length ? 1 : 0}/${searchMatches.length}`;
  focusSearch();
}

function focusSearch(): void {
  if (searchMatches.length === 0) return;
  searchIndex = (searchIndex + searchMatches.length) % searchMatches.length;
  searchMatches[searchIndex].scrollIntoView({ block: "center", behavior: "smooth" });
  $("#search-count").textContent = `${searchIndex + 1}/${searchMatches.length}`;
}

async function getCommands(): Promise<[string, string][]> {
  if (!commandsCache) commandsCache = await invoke<[string, string][]>("list_commands");
  return commandsCache;
}

async function refreshSlashHints(): Promise<void> {
  const value = composer.value;
  if (!value.startsWith("/")) { slashHints.classList.add("hidden"); return; }
  try {
    const commands = await getCommands();
    const query = value.split(/\s/)[0].toLowerCase();
    const matches = commands.filter(([name]) => name.startsWith(query));
    if (matches.length === 0) { slashHints.classList.add("hidden"); return; }
    slashHints.innerHTML = matches.map(([name, hint]) => `<div class="hint" data-command="${name}"><strong>${name}</strong><span>${escapeHtml(hint)}</span></div>`).join("");
    slashHints.classList.remove("hidden");
    slashHints.querySelectorAll<HTMLElement>(".hint").forEach((element) => {
      element.addEventListener("click", () => {
        composer.value = `${element.dataset.command} `;
        slashHints.classList.add("hidden");
        composer.focus();
      });
    });
  } catch { slashHints.classList.add("hidden"); }
}

function wire(): void {
  thread.addEventListener("scroll", () => {
    const distanceFromBottom = thread.scrollHeight - thread.scrollTop - thread.clientHeight;
    stickToBottom = distanceFromBottom <= 90;
    if (thread.scrollTop <= 80 && hasOlderMessages && !loadingOlder) void loadOlderMessages();
  });
  document.addEventListener("click", (event) => {
    const stopper = (event.target as HTMLElement).closest<HTMLElement>("[data-abort-task]");
    if (stopper) {
      event.preventDefault();
      event.stopPropagation();
      const id = stopper.dataset.abortTask ?? "";
      if (id) {
        stopper.setAttribute("disabled", "disabled");
        void invoke("abort_subagent", { id }).catch((error) => {
          console.error("abort_subagent", error);
          stopper.removeAttribute("disabled");
        });
      }
      return;
    }
    const opener = (event.target as HTMLElement).closest<HTMLElement>("[data-open-path]");
    if (opener) {
      event.preventDefault();
      const path = opener.dataset.openPath ?? "";
      if (path) void invoke("open_path", { path }).catch((error) => console.error("open_path", error));
      return;
    }
    const anchor = (event.target as HTMLElement).closest<HTMLAnchorElement>("a[href]");
    if (!anchor) return;
    const href = anchor.getAttribute("href") ?? "";
    if (!/^(https?:\/\/|mailto:)/i.test(href)) return;
    event.preventDefault();
    void invoke("open_external", { url: href }).catch((error) => console.error("open_external", error));
  });
  document.addEventListener("dragover", (event) => event.preventDefault());
  document.addEventListener("drop", (event) => {
    event.preventDefault();
    const files = Array.from(event.dataTransfer?.files ?? []) as (File & { path?: string })[];
    const paths = files.map((file) => file.path).filter((path): path is string => Boolean(path));
    if (paths.length > 0) {
      setDropActive(false);
      void addDroppedPaths(paths);
    }
  });
  $("#attachments-strip").addEventListener("click", (event) => {
    const button = (event.target as HTMLElement).closest<HTMLElement>("[data-attachment-remove]");
    if (!button) return;
    const index = Number(button.dataset.attachmentRemove);
    if (Number.isInteger(index) && index >= 0 && index < pendingAttachments.length) {
      pendingAttachments.splice(index, 1);
      renderPendingAttachments();
    }
  });
  $("#queue-strip").addEventListener("click", (event) => {
    const button = (event.target as HTMLElement).closest<HTMLElement>("[data-queue-remove]");
    if (!button) return;
    const index = Number(button.dataset.queueRemove);
    if (Number.isInteger(index) && index >= 0 && index < messageQueue.length) {
      messageQueue.splice(index, 1);
      renderQueue();
    }
  });
  composer.addEventListener("input", () => {
    composer.style.height = "auto";
    composer.style.height = `${Math.min(composer.scrollHeight, 180)}px`;
    updateComposerSendState();
    if (subagentMode) slashHints.classList.add("hidden");
    else void refreshSlashHints();
  });
  composer.addEventListener("keydown", (event) => {
    if (event.key === "Enter" && !event.shiftKey) { event.preventDefault(); void sendMessage(); }
  });
  btnSend.addEventListener("click", () => void sendMessage());
  btnStop.addEventListener("click", () => void stopGeneration());
  btnNewTask.addEventListener("click", () => setSubagentMode(!subagentMode));
  $("#subagent-cancel").addEventListener("click", () => {
    setSubagentMode(false);
    composer.focus();
  });
  $("#btn-settings").addEventListener("click", () => openSettings());
  $("#btn-memory").addEventListener("click", () => void openMemory());
  $("#btn-palette").addEventListener("click", openPalette);
  $("#btn-plan").addEventListener("click", togglePlan);
  $("#btn-search").addEventListener("click", openSearch);
  $("#btn-quit").addEventListener("click", () => void invoke("quit_app"));
  $("#settings-close").addEventListener("click", closeSettings);
  settingsOverlay.addEventListener("click", (event) => { if (event.target === settingsOverlay) closeSettings(); });
  $("#memory-close").addEventListener("click", () => memoryOverlay.classList.add("hidden"));
  memoryOverlay.addEventListener("click", (event) => { if (event.target === memoryOverlay) memoryOverlay.classList.add("hidden"); });
  $("#ask-cancel").addEventListener("click", () => void cancelAsk());
  paletteOverlay.addEventListener("click", (event) => { if (event.target === paletteOverlay) paletteOverlay.classList.add("hidden"); });
  document.querySelectorAll<HTMLElement>("#settings-tabs button").forEach((button) => {
    button.addEventListener("click", () => { settingsTab = button.dataset.tab ?? "providers"; openSettings(settingsTab); });
  });
  $("#settings-body").addEventListener("click", (event) => void handleSettingsClick(event));
  $("#settings-body").addEventListener("change", (event) => {
    const target = event.target as HTMLElement | null;
    if (!target) return;
    if (target.id === "style-profanity" || target.id === "style-manual") {
      void saveStyleFromForm().catch((error) => console.error("save style failed", error));
    } else if (["general-threshold", "general-autopilot", "general-answer", "general-font", "general-memory-curation"].includes(target.id)) {
      void saveGeneralFromForm().catch((error) => console.error("save general failed", error));
    }
  });
  paletteInput.addEventListener("input", () => { paletteIndex = 0; renderPalette(); });
  paletteInput.addEventListener("keydown", (event) => {
    if (event.key === "ArrowDown") { event.preventDefault(); paletteIndex = Math.min(paletteIndex + 1, paletteItems.length - 1); renderPalette(); }
    if (event.key === "ArrowUp") { event.preventDefault(); paletteIndex = Math.max(paletteIndex - 1, 0); renderPalette(); }
    if (event.key === "Enter") { event.preventDefault(); executePalette(paletteIndex); }
    if (event.key === "Escape") paletteOverlay.classList.add("hidden");
  });
  $<HTMLInputElement>("#memory-search").addEventListener("input", (event) => {
    if (memorySearchTimer !== null) window.clearTimeout(memorySearchTimer);
    const query = (event.target as HTMLInputElement).value;
    memorySearchTimer = window.setTimeout(() => {
      memorySearchTimer = null;
      void renderMemoryList(query);
    }, 180);
  });
  $("#memory-add-btn").addEventListener("click", async () => {
    const input = $<HTMLInputElement>("#memory-new");
    const content = input.value.trim();
    if (!content) return;
    await invoke("add_memory", { content, area: $<HTMLSelectElement>("#memory-area").value, pinned: $<HTMLInputElement>("#memory-pinned").checked });
    input.value = "";
    await renderMemoryList();
    await refreshMemoryStats();
  });
  $("#memory-list").addEventListener("click", async (event) => {
    const button = (event.target as HTMLElement).closest<HTMLElement>("[data-memory-del]");
    if (!button) return;
    await invoke("delete_memory", { id: Number(button.dataset.memoryDel) });
    await renderMemoryList($<HTMLInputElement>("#memory-search").value);
    await refreshMemoryStats();
  });
  $<HTMLInputElement>("#search-input").addEventListener("input", () => {
    if (transcriptSearchTimer !== null) window.clearTimeout(transcriptSearchTimer);
    transcriptSearchTimer = window.setTimeout(() => {
      transcriptSearchTimer = null;
      performSearch();
    }, 90);
  });
  $("#search-next").addEventListener("click", () => { searchIndex += 1; focusSearch(); });
  $("#search-prev").addEventListener("click", () => { searchIndex -= 2; focusSearch(); });
  $("#search-close").addEventListener("click", () => searchBar.classList.add("hidden"));
  window.addEventListener("keydown", (event) => {
    const meta = event.metaKey || event.ctrlKey;
    if (event.key === "Escape") {
      if (!paletteOverlay.classList.contains("hidden")) paletteOverlay.classList.add("hidden");
      else if (!settingsOverlay.classList.contains("hidden")) closeSettings();
      else if (!memoryOverlay.classList.contains("hidden")) memoryOverlay.classList.add("hidden");
      else if (subagentMode) setSubagentMode(false);
      else if (streaming) void stopGeneration();
      return;
    }
    if (!meta) return;
    const key = event.key.toLowerCase();
    if (key === "k") { event.preventDefault(); openPalette(); }
    else if (key === "f") { event.preventDefault(); openSearch(); }
    else if (key === ",") { event.preventDefault(); openSettings(); }
    else if (key === "m" && event.shiftKey) { event.preventDefault(); void openMemory(); }
    else if (key === "p" && event.shiftKey) { event.preventDefault(); togglePlan(); }
    else if (key === "k" && event.shiftKey) { event.preventDefault(); messages = []; hasOlderMessages = false; renderThread(); }
    else if (key === "g") { event.preventDefault(); searchIndex += event.shiftKey ? -1 : 1; focusSearch(); }
  });
  updateComposerSendState();
}

async function wireEvents(): Promise<void> {
  try {
    await getCurrentWebview().onDragDropEvent((event) => {
      const payload = event.payload;
      if (payload.type === "enter" || payload.type === "over") {
        setDropActive(true);
      } else if (payload.type === "drop") {
        setDropActive(false);
        void addDroppedPaths(payload.paths);
      } else {
        setDropActive(false);
      }
    });
  } catch (error) {
    console.error("drag-drop listener failed", error);
  }
  await listen<Json>("ask-request", (event) => {
    askQueue.push(event.payload);
    if (!currentAsk) showNextAsk();
  });
  await listen<Json>("subagent-event", (event) => {
    handleSubagentEvent(event.payload);
  });
  await listen<Json>("chat-event", (event) => {
    const payload = event.payload;
    if (!currentStream) return;
    switch (payload.type) {
      case "stepStarted": {
        const step = Number(payload.step ?? 0);
        if (step > 0) {
          const last = currentStream.blocks[currentStream.blocks.length - 1];
          if (last?.kind === "text") {
            last.text = ensureStepParagraph(last.text);
            scheduleStreamingUpdate("text");
          }
          currentStream.reasoning = ensureStepParagraph(currentStream.reasoning);
          if (currentStream.reasoning) scheduleStreamingUpdate("reasoning");
        }
        break;
      }
      case "delta": {
        const delta = String(payload.text ?? "");
        const last = currentStream.blocks[currentStream.blocks.length - 1];
        if (last?.kind === "text") last.text += delta;
        else currentStream.blocks.push({ kind: "text", text: delta, tools: [] });
        scheduleStreamingUpdate("text");
        break;
      }
      case "reasoning":
        currentStream.reasoning += payload.text ?? "";
        scheduleStreamingUpdate("reasoning");
        break;
      case "retract": {
        const textChars = Number(payload.text_chars ?? payload.textChars ?? 0);
        const reasoningChars = Number(payload.reasoning_chars ?? payload.reasoningChars ?? 0);
        retractStream(currentStream, textChars, reasoningChars);
        if (textChars > 0) scheduleStreamingUpdate("tools");
        if (reasoningChars > 0) scheduleStreamingUpdate("reasoning");
        break;
      }
      case "warning": {
        const note = String(payload.text ?? "");
        if (note) {
          currentStream.warning = currentStream.warning ? `${currentStream.warning} ${note}` : note;
          scheduleStreamingUpdate("warning");
        }
        break;
      }
      case "toolStarted": {
        const last = currentStream.blocks[currentStream.blocks.length - 1];
        let block: StreamBlock;
        if (last?.kind === "tools") {
          block = last;
        } else {
          block = { kind: "tools", text: "", tools: [] };
          currentStream.blocks.push(block);
        }
        block.tools.push({
          key: `pending-${block.tools.length}`,
          name: payload.name,
          summary: prettySummary(payload.name, payload.summary, ""),
          arguments: "",
          output: "",
          isError: false,
          running: true,
          imagePath: "",
        });
        scheduleStreamingUpdate("tools");
        break;
      }
      case "toolFinished": {
        const argumentsText = String(payload.arguments ?? "");
        const block = [...currentStream.blocks].reverse().find((item) => item.kind === "tools");
        const fallbackIndex = block?.tools.length ?? 0;
        const entry: ToolTrace = {
          key: String(payload.call_id ?? payload.callID ?? `finished-${fallbackIndex}`),
          name: payload.name,
          summary: prettySummary(payload.name, payload.summary, argumentsText),
          arguments: argumentsText,
          output: String(payload.output ?? ""),
          isError: Boolean(payload.is_error ?? payload.isError),
          running: false,
          imagePath: String(payload.image_path ?? payload.imagePath ?? ""),
        };
        if (block) {
          let index = block.tools.findIndex((tool) => tool.running && tool.name === payload.name);
          if (index < 0) index = block.tools.findIndex((tool) => tool.key === entry.key);
          if (index >= 0) block.tools[index] = entry; else block.tools.push(entry);
        } else {
          currentStream.blocks.push({ kind: "tools", text: "", tools: [entry] });
        }
        scheduleStreamingUpdate("tools");
        break;
      }
      case "truncated": {
        currentStream.warning = truncationWarningText(String(payload.reason ?? ""));
        scheduleStreamingUpdate("warning");
        break;
      }
      default: break;
    }
  });
}

wire();
void wireEvents();
void boot();
