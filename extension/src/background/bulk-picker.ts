export function bulkPickerUrl(tabId: number, mode: 'all' | 'selection'): string {
  return chrome.runtime.getURL(
    `bulk/index.html?tab=${encodeURIComponent(String(tabId))}&mode=${mode}`,
  );
}

export function openBulkPickerForTab(tabId: number, mode: 'all' | 'selection'): void {
  try {
    chrome.tabs.create({ url: bulkPickerUrl(tabId, mode) }, () => {
      // Reading lastError suppresses unchecked runtime errors if the tab cannot be created.
      void chrome.runtime.lastError;
    });
  } catch {
    // Extension context invalidated.
  }
}
