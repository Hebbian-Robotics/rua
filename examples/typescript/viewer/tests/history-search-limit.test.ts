import { expect, test } from "vitest";
import {
  HISTORY_SEARCH_TEXT_LIMIT_BYTES,
  historySearchTextByteLength,
  isHistorySearchTextTooLong,
} from "../src/features/history/history-search-limit.js";

const han = "检";

test("the search text limit counts UTF-8 bytes, as the server does", () => {
  expect(HISTORY_SEARCH_TEXT_LIMIT_BYTES).toBe(512);
  expect(historySearchTextByteLength(han)).toBe(3);
});

test("512 ASCII bytes and 512 bytes of multi-byte text are accepted", () => {
  const multibyteText = `${han.repeat(170)}aa`;
  expect(isHistorySearchTextTooLong("a".repeat(512))).toBe(false);
  expect(historySearchTextByteLength(multibyteText)).toBe(512);
  expect(isHistorySearchTextTooLong(multibyteText)).toBe(false);
});

test("513 bytes of multi-byte text are refused even though it is 171 characters", () => {
  const text = han.repeat(171);
  expect(text.length).toBe(171);
  expect(historySearchTextByteLength(text)).toBe(513);
  expect(isHistorySearchTextTooLong(text)).toBe(true);
});
