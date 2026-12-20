import { isThemeSetting, resolveTheme, ThemeSetting } from '../theme';
import { BULK_STATUS_AWAITING, summarizeBulkResults } from './results';
import { classifyUrl, filenameFromUrl } from './classify';
import {
  BulkChip,
  BulkItem,
  CompiledFilter,
  compileFilter,
  MAX_BULK_ITEMS,
  matchesChip,
} from './collect';

interface CollectOk {
  ok: true;
  items: BulkItem[];
  truncated: boolean;
  pageTitle: string;
  pageUrl: string;
  reason?: string;
}

interface CollectErr {
  ok: false;
  code?: string;
  message?: string;
}

interface BulkItemResult {
  url: string;
  ok: boolean;
  status?: string;
  code?: string;
  message?: string;
}

interface BulkSendResponse {
  ok?: boolean;
  results?: BulkItemResult[];
  code?: string;
  message?: string;
  skipped?: number;
}

const ROW_HEIGHT = 56;
const OVERSCAN = 6;
const FILTER_DEBOUNCE_MS = 50;

const params = new URLSearchParams(location.search);
const tabParam = Number(params.get('tab'));
const mode: 'all' | 'selection' = params.get('mode') === 'selection' ? 'selection' : 'all';

const pageTitleEl = document.getElementById('page-title')!;
const pageUrlEl = document.getElementById('page-url')!;
const modeChipEl = document.getElementById('mode-chip')!;
const btnClose = document.getElementById('btn-close') as HTMLButtonElement;
const searchInput = document.getElementById('search-input') as HTMLInputElement;
const searchError = document.getElementById('search-error')!;
const chipsEl = document.getElementById('chips')!;
const counterEl = document.getElementById('counter')!;
const btnSelectAll = document.getElementById('btn-select-all') as HTMLButtonElement;
const btnClear = document.getElementById('btn-clear') as HTMLButtonElement;
const listShell = document.getElementById('list-shell')!;
const listEmpty = document.getElementById('list-empty')!;
const emptyText = document.getElementById('empty-text')!;
const listTop = document.getElementById('list-top')!;
const listRows = document.getElementById('list-rows')!;
const listBottom = document.getElementById('list-bottom')!;
const statusEl = document.getElementById('status')!;
const btnCopy = document.getElementById('btn-copy') as HTMLButtonElement;
const btnDownload = document.getElementById('btn-download') as HTMLButtonElement;

let allItems: BulkItem[] = [];
let shownItems: BulkItem[] = [];
const selectedUrls = new Set<string>();
let filter: CompiledFilter = compileFilter('');
let activeChip: BulkChip = mode === 'selection' ? 'link' : 'all';
let lastClickedIndex = -1;
let renderQueued = false;
let filterTimer: number | undefined;
let busy = false;
let hasScanned = false;
let collectReason: string | undefined;
let collectError: string | undefined;
let currentPageUrl = '';
const resultByUrl = new Map<string, BulkItemResult>();

function tr(key: string, substitutions?: string[]): string {
  try {
    return chrome.i18n?.getMessage?.(key, substitutions) || '';
  } catch {
    return '';
  }
}

function applyI18n(): void {
  document.documentElement.lang = chrome.i18n?.getUILanguage?.() || 'en';
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n]'))) {
    el.textContent = tr(el.dataset.i18n!);
  }
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-title]'))) {
    el.title = tr(el.dataset.i18nTitle!);
  }
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-aria]'))) {
    el.setAttribute('aria-label', tr(el.dataset.i18nAria!));
  }
  for (const el of Array.from(document.querySelectorAll<HTMLElement>('[data-i18n-placeholder]'))) {
    (el as HTMLInputElement | HTMLTextAreaElement).placeholder = tr(el.dataset.i18nPlaceholder!);
  }
}

let themeSetting: ThemeSetting = 'system';

function applyTheme(): void {
  const prefersLight = window.matchMedia('(prefers-color-scheme: light)').matches;
  document.documentElement.dataset.theme = resolveTheme(themeSetting, prefersLight, 'system');
}

window.matchMedia('(prefers-color-scheme: light)').addEventListener?.('change', applyTheme);

function loadTheme(): void {
  try {
    chrome.runtime.sendMessage(
      { type: 'GET_STATE' },
      (resp: { snapshot?: { settings?: { theme?: unknown } } } | undefined) => {
        const theme = resp?.snapshot?.settings?.theme;
        if (isThemeSetting(theme)) {
          themeSetting = theme;
          applyTheme();
        }
      },
    );
  } catch {
    // Daemon/background unavailable; keep the system theme.
  }
}

function sendRuntimeMessage<T>(message: unknown): Promise<T | undefined> {
  return new Promise((resolve) => {
    try {
      chrome.runtime.sendMessage(message, (resp: T) => {
        const error = chrome.runtime.lastError;
        if (error) {
          resolve(undefined);
          return;
        }
        resolve(resp);
      });
    } catch {
      resolve(undefined);
    }
  });
}

function categoryLabel(item: BulkItem): string {
  const classification = classifyUrl(item.url, { kind: item.kind, filename: item.filenameHint });
  switch (classification.category) {
    case 'video':
      return tr('bulkChipVideos');
    case 'audio':
      return tr('bulkChipAudio');
    case 'image':
      return tr('bulkChipImages');
    case 'document':
      return tr('bulkChipDocuments');
    case 'archive':
      return tr('bulkChipArchives');
    default:
      return tr('bulkChipOther');
  }
}

function shortUrl(url: string): string {
  try {
    const parsed = new URL(url);
    const path = parsed.pathname === '/' ? '' : parsed.pathname + parsed.search;
    const compact = path.length > 72 ? `${path.slice(0, 69)}…` : path;
    return `${parsed.hostname.replace(/^www\./, '')}${compact}`;
  } catch {
    return url.length > 90 ? `${url.slice(0, 87)}…` : url;
  }
}

function setStatus(text: string, tone: 'info' | 'ok' | 'error' | 'warn' = 'info'): void {
  statusEl.textContent = text;
  statusEl.className = tone === 'info' ? 'status' : `status ${tone}`;
}

function syncChips(): void {
  for (const button of Array.from(document.querySelectorAll<HTMLButtonElement>('[data-chip]'))) {
    const active = button.dataset.chip === activeChip;
    button.classList.toggle('active', active);
    button.setAttribute('aria-selected', String(active));
  }
}

function updateEmptyText(): void {
  if (!hasScanned) {
    emptyText.textContent = tr('bulkLoading');
    return;
  }
  if (collectError) {
    emptyText.textContent = collectError;
    return;
  }
  if (collectReason === 'empty_selection') {
    emptyText.textContent = tr('bulkEmptySelection');
    return;
  }
  if (collectReason === 'no_links') {
    emptyText.textContent = tr('bulkNoLinksInSelection');
    return;
  }
  emptyText.textContent = tr('bulkEmpty');
}

function updateChrome(): void {
  counterEl.textContent = tr('bulkCounter', [String(selectedUrls.size), String(shownItems.length)]);
  btnSelectAll.disabled = busy || shownItems.length === 0;
  btnClear.disabled = busy || selectedUrls.size === 0;
  btnDownload.disabled = busy || selectedUrls.size === 0;
  btnCopy.disabled = busy || selectedUrls.size === 0;
  btnDownload.textContent = busy
    ? tr('bulkSending')
    : tr('bulkDownloadBtn', [String(selectedUrls.size)]);
  btnCopy.textContent = tr('bulkCopyBtn', [String(selectedUrls.size)]);
}

function renderRow(item: BulkItem, index: number): HTMLElement {
  const row = document.createElement('div');
  row.className = 'row';
  row.setAttribute('role', 'listitem');
  row.dataset.index = String(index);
  row.dataset.url = item.url;
  const isSelected = selectedUrls.has(item.url);
  row.classList.toggle('selected', isSelected);

  const check = document.createElement('input');
  check.type = 'checkbox';
  check.className = 'row-check';
  check.checked = isSelected;
  check.setAttribute('aria-label', item.name || item.url);
  row.appendChild(check);

  const thumb = document.createElement('div');
  thumb.className = 'thumb';
  const classification = classifyUrl(item.url, { kind: item.kind, filename: item.filenameHint });
  const thumbUrl = item.thumb || (classification.category === 'image' ? item.url : '');
  if (thumbUrl) {
    const img = document.createElement('img');
    img.src = thumbUrl;
    img.alt = '';
    img.loading = 'lazy';
    img.referrerPolicy = 'no-referrer';
    img.addEventListener('error', () => {
      img.remove();
      thumb.classList.add('thumb-empty');
    });
    thumb.appendChild(img);
  } else {
    thumb.classList.add('thumb-empty');
  }
  row.appendChild(thumb);

  const info = document.createElement('div');
  info.className = 'row-info';
  const nameEl = document.createElement('div');
  nameEl.className = 'row-name';
  const displayName = item.name || filenameFromUrl(item.url) || item.url;
  nameEl.textContent = displayName;
  nameEl.title = displayName;
  const metaEl = document.createElement('div');
  metaEl.className = 'row-meta';
  const metaText = shortUrl(item.url);
  metaEl.textContent = metaText;
  metaEl.title = item.url;
  info.append(nameEl, metaEl);
  row.appendChild(info);

  const side = document.createElement('div');
  side.className = 'row-side';
  const cat = document.createElement('span');
  cat.className = 'cat-chip';
  cat.textContent = categoryLabel(item);
  side.appendChild(cat);

  const result = resultByUrl.get(item.url);
  if (result && !result.ok) {
    const awaiting = result.status === BULK_STATUS_AWAITING;
    row.classList.add(awaiting ? 'row-awaiting' : 'row-error');
    const mark = document.createElement('span');
    mark.className = awaiting ? 'row-awaiting-mark' : 'row-error-mark';
    mark.textContent = awaiting ? '…' : '!';
    mark.title = result.message || result.code || (awaiting
      ? tr('bulkAwaitingConfirmation')
      : tr('popupStatusFailed'));
    side.appendChild(mark);
  } else if (result && result.ok) {
    const mark = document.createElement('span');
    mark.className = 'row-ok-mark';
    mark.textContent = '✓';
    mark.title = tr('popupStatusCompleted');
    side.appendChild(mark);
  }
  row.appendChild(side);
  return row;
}

function renderList(): void {
  const total = shownItems.length;
  listEmpty.classList.toggle('hidden', total > 0);
  if (total === 0) {
    listRows.replaceChildren();
    listTop.style.height = '0px';
    listBottom.style.height = '0px';
    updateEmptyText();
    return;
  }
  listEmpty.classList.add('hidden');
  const viewport = listShell.clientHeight || Math.max(200, window.innerHeight - 250);
  const start = Math.max(0, Math.floor(listShell.scrollTop / ROW_HEIGHT) - OVERSCAN);
  const end = Math.min(
    total,
    start + Math.ceil(viewport / ROW_HEIGHT) + OVERSCAN * 2,
  );
  listTop.style.height = `${start * ROW_HEIGHT}px`;
  listBottom.style.height = `${Math.max(0, total - end) * ROW_HEIGHT}px`;
  const fragment = document.createDocumentFragment();
  for (let i = start; i < end; i += 1) {
    fragment.appendChild(renderRow(shownItems[i], i));
  }
  listRows.replaceChildren(fragment);
}

function syncVisibleSelection(): void {
  for (const row of Array.from(listRows.querySelectorAll<HTMLElement>('.row'))) {
    const url = row.dataset.url;
    if (!url) continue;
    const isSelected = selectedUrls.has(url);
    row.classList.toggle('selected', isSelected);
    const check = row.querySelector<HTMLInputElement>('.row-check');
    if (check) check.checked = isSelected;
  }
}

function recompute(): void {
  shownItems = allItems.filter(
    (item) => matchesChip(item, activeChip) && filter.test(item),
  );
  lastClickedIndex = -1;
  listShell.scrollTop = 0;
  renderList();
  updateChrome();
}

function selectItem(url: string, checked: boolean): boolean {
  if (checked) {
    if (selectedUrls.has(url)) return true;
    if (selectedUrls.size >= MAX_BULK_ITEMS) return false;
    selectedUrls.add(url);
  } else {
    selectedUrls.delete(url);
  }
  return true;
}

function applySelection(index: number, checked: boolean, range: boolean): void {
  let capped = false;
  if (range && lastClickedIndex >= 0 && lastClickedIndex < shownItems.length) {
    const from = Math.min(lastClickedIndex, index);
    const to = Math.max(lastClickedIndex, index);
    for (let i = from; i <= to; i += 1) {
      if (!selectItem(shownItems[i].url, checked)) {
        capped = true;
        break;
      }
    }
  } else if (!selectItem(shownItems[index].url, checked)) {
    capped = true;
  }
  if (capped) setStatus(tr('bulkErrorTooMany'), 'warn');
  syncVisibleSelection();
  updateChrome();
}

function applyFilterInput(value: string): void {
  filter = compileFilter(value);
  if (filter.kind === 'invalid') {
    const detail = (filter.error ?? '').replace(/^Invalid regular expression:\s*/i, '');
    searchError.textContent = detail
      ? `${tr('bulkInvalidRegex')}: ${detail}`
      : tr('bulkInvalidRegex');
    searchError.classList.remove('hidden');
    searchInput.classList.add('invalid');
  } else {
    searchError.textContent = '';
    searchError.classList.add('hidden');
    searchInput.classList.remove('invalid');
  }
  recompute();
}

async function loadItems(): Promise<void> {
  hasScanned = false;
  collectReason = undefined;
  collectError = undefined;
  allItems = [];
  shownItems = [];
  selectedUrls.clear();
  resultByUrl.clear();
  renderList();
  updateChrome();

  if (!Number.isInteger(tabParam) || tabParam < 0) {
    hasScanned = true;
    collectError = tr('bulkErrorPageUnreachable');
    setStatus(collectError, 'error');
    renderList();
    updateEmptyText();
    return;
  }

  setStatus(tr('bulkLoading'), 'info');
  const response = await sendRuntimeMessage<CollectOk | CollectErr>({
    type: 'COLLECT_PAGE_ITEMS',
    tabId: tabParam,
    mode,
  });
  hasScanned = true;
  if (!response || response.ok !== true) {
    const failure = response as CollectErr | undefined;
    collectError = failure?.message || tr('bulkErrorPageUnreachable');
    setStatus(collectError, 'error');
    renderList();
    updateChrome();
    updateEmptyText();
    return;
  }

  allItems = Array.isArray(response.items) ? response.items : [];
  currentPageUrl = response.pageUrl || '';
  collectReason = response.reason;
  pageTitleEl.textContent = response.pageTitle || '';
  pageTitleEl.title = response.pageTitle || '';
  pageUrlEl.textContent = currentPageUrl;
  pageUrlEl.title = currentPageUrl;
  if (response.pageTitle) {
    document.title = `${tr('bulkTitle')} — ${response.pageTitle}`;
  }
  if (mode === 'selection') {
    for (const item of allItems) {
      if (selectedUrls.size >= MAX_BULK_ITEMS) break;
      selectedUrls.add(item.url);
    }
  }
  if (response.truncated) {
    setStatus(tr('bulkTruncated'), 'warn');
  } else if (mode === 'selection' && allItems.length > MAX_BULK_ITEMS) {
    setStatus(tr('bulkErrorTooMany'), 'warn');
  } else {
    setStatus('', 'info');
  }
  recompute();
}

listShell.addEventListener(
  'scroll',
  () => {
    if (renderQueued) return;
    renderQueued = true;
    requestAnimationFrame(() => {
      renderQueued = false;
      renderList();
    });
  },
  { passive: true },
);

window.addEventListener('resize', () => renderList());

searchInput.addEventListener('input', () => {
  clearTimeout(filterTimer);
  const value = searchInput.value;
  filterTimer = window.setTimeout(() => {
    filterTimer = undefined;
    applyFilterInput(value);
  }, FILTER_DEBOUNCE_MS);
});

chipsEl.addEventListener('click', (event) => {
  const button = (event.target as HTMLElement | null)?.closest<HTMLButtonElement>('[data-chip]');
  if (!button) return;
  activeChip = button.dataset.chip as BulkChip;
  syncChips();
  recompute();
});

listRows.addEventListener('click', (event) => {
  const target = event.target as HTMLElement | null;
  const row = target?.closest<HTMLElement>('.row');
  if (!row) return;
  const index = Number(row.dataset.index);
  const item = shownItems[index];
  if (!item) return;
  const isCheckbox = target instanceof HTMLInputElement && target.classList.contains('row-check');
  const nextChecked = isCheckbox ? target.checked : !selectedUrls.has(item.url);
  const range = event instanceof MouseEvent && event.shiftKey;
  applySelection(index, nextChecked, range);
  lastClickedIndex = index;
});

btnSelectAll.addEventListener('click', () => {
  let capped = false;
  for (const item of shownItems) {
    if (selectedUrls.has(item.url)) continue;
    if (!selectItem(item.url, true)) {
      capped = true;
      break;
    }
  }
  if (capped) setStatus(tr('bulkErrorTooMany'), 'warn');
  renderList();
  updateChrome();
});

btnClear.addEventListener('click', () => {
  selectedUrls.clear();
  renderList();
  updateChrome();
});

btnCopy.addEventListener('click', async () => {
  if (busy) return;
  const urls = allItems.filter((item) => selectedUrls.has(item.url)).map((item) => item.url);
  if (!urls.length) return;
  try {
    await navigator.clipboard.writeText(urls.join('\n'));
    setStatus(tr('bulkCopied', [String(urls.length)]), 'ok');
  } catch {
    setStatus(tr('bulkCopyFailed'), 'error');
  }
});

btnDownload.addEventListener('click', async () => {
  if (busy) return;
  const selectedItems = allItems
    .filter((item) => selectedUrls.has(item.url))
    .slice(0, MAX_BULK_ITEMS);
  if (!selectedItems.length) return;
  const items = selectedItems.map((item) => ({
    url: item.url,
    filenameHint: item.filenameHint || undefined,
  }));
  busy = true;
  resultByUrl.clear();
  setStatus(tr('bulkSending'), 'info');
  updateChrome();
  renderList();

  const response = await sendRuntimeMessage<BulkSendResponse>({
    type: 'BULK_DOWNLOAD',
    items,
    referrer: currentPageUrl || undefined,
    tabId: tabParam,
  });
  busy = false;
  if (!response) {
    setStatus(tr('bulkErrorDaemon'), 'error');
    updateChrome();
    renderList();
    return;
  }
  if (response.ok !== true || !Array.isArray(response.results)) {
    const reason = response.message || response.code || tr('bulkErrorDaemon');
    setStatus(tr('bulkSendFailed', [reason]), 'error');
    updateChrome();
    renderList();
    return;
  }

  for (const result of response.results) {
    if (!result || typeof result.url !== 'string') continue;
    resultByUrl.set(result.url, result);
  }
  const { okCount, awaiting, failures } = summarizeBulkResults(response.results);
  const summary = tr('bulkResultSummary', [
    String(okCount),
    String(awaiting.length),
    String(failures.length),
  ]);
  const previewItems = failures.length ? failures : awaiting;
  if (previewItems.length) {
    const preview = previewItems
      .slice(0, 3)
      .map(
        (item) =>
          `${shortUrl(item.url)}: ${item.message || item.code || tr('popupStatusFailed')}`,
      )
      .join('; ');
    setStatus(`${summary} — ${preview}`, failures.length ? 'error' : 'warn');
  } else {
    setStatus(summary, 'ok');
  }
  updateChrome();
  renderList();
});

btnClose.addEventListener('click', () => {
  try {
    chrome.tabs.getCurrent((tab) => {
      const error = chrome.runtime.lastError;
      if (!error && typeof tab?.id === 'number') {
        chrome.tabs.remove(tab.id);
      } else {
        window.close();
      }
    });
  } catch {
    window.close();
  }
});

void (async () => {
  applyI18n();
  applyTheme();
  modeChipEl.textContent = mode === 'selection' ? tr('bulkModeSelection') : tr('bulkModeAll');
  syncChips();
  loadTheme();
  updateChrome();
  await loadItems();
})();
