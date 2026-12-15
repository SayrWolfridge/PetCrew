import { describe, expect, it } from "vitest";
import { relayErrorMessage } from "./relay-error";

describe("relayErrorMessage", () => {
  it("preserves the string returned by a Tauri command", () => {
    expect(
      relayErrorMessage("Windows не запустила штатную задачу Relay", "fallback"),
    ).toBe("Windows не запустила штатную задачу Relay");
  });

  it("preserves Error.message", () => {
    expect(relayErrorMessage(new Error("health timeout"), "fallback")).toBe(
      "health timeout",
    );
  });

  it("uses the bounded fallback for unknown and empty values", () => {
    expect(relayErrorMessage({ detail: "ignored" }, "fallback")).toBe("fallback");
    expect(relayErrorMessage("  ", "fallback")).toBe("fallback");
  });
});
