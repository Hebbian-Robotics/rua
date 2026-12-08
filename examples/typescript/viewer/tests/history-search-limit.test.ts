import { expect, test } from "vitest";
import { isHistorySearchTextTooLong } from "../src/features/history/history-search-limit.js";

const han = "检";

test("the search accepts 512 UTF-8 bytes and rejects 513", () => {
  expect(isHistorySearchTextTooLong("a".repeat(512))).toBe(false);
  expect(isHistorySearchTextTooLong(`${han.repeat(170)}aa`)).toBe(false);
  expect(isHistorySearchTextTooLong(han.repeat(171))).toBe(true);
});
