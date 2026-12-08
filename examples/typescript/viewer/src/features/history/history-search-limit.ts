export const HISTORY_SEARCH_TEXT_LIMIT_BYTES = 512;

export function isHistorySearchTextTooLong(text: string) {
  return (
    new TextEncoder().encode(text).length > HISTORY_SEARCH_TEXT_LIMIT_BYTES
  );
}
