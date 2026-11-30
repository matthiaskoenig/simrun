import { describe, expect, it } from "vitest";
import { runRecord } from "../test/fixtures";
import { browserName, browserOf } from "./browser-run";

describe("browserOf", () => {
  it("is this browser for a run of its store, whatever its record names", () => {
    expect(browserOf(runRecord({ backend: "browser" }), true)).toBe("this");
    expect(browserOf(runRecord(), true)).toBe("this");
  });

  it("is another browser for a run of the service whose record names the browser backend", () => {
    expect(browserOf(runRecord({ backend: "browser" }), false)).toBe("other");
  });

  it("is none for a run of a backend of the service, or a record without a backend", () => {
    expect(browserOf(runRecord({ backend: "argo" }), false)).toBeNull();
    expect(browserOf(runRecord({ backend: "local" }), false)).toBeNull();
    expect(browserOf(runRecord({ backend: null }), false)).toBeNull();
    expect(browserOf(runRecord(), false)).toBeNull();
  });
});

describe("browserName", () => {
  it("names this browser or a browser", () => {
    expect(browserName("this")).toBe("this browser");
    expect(browserName("other")).toBe("a browser");
  });
});
