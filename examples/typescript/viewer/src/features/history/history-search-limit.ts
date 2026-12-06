export const HISTORY_SEARCH_TEXT_LIMIT_BYTES = 512;

export function historySearchTextByteLength(text: string) {
  return new TextEncoder().encode(text).length;
}

export function isHistorySearchTextTooLong(text: string) {
  return historySearchTextByteLength(text) > HISTORY_SEARCH_TEXT_LIMIT_BYTES;
}
