import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { auth } from "../auth";
import { loadTheModule } from "../../packages/simrun-core/test/wasm";
import { ApiError, api } from "./client";

// the client of the web app with the module of the core: refusals and bodies as
// the client of the command line gives and sends them (`simrun_client::api`)
function json(value: unknown, status = 200): Response {
  return new Response(JSON.stringify(value), { status, statusText: status === 422 ? "Unprocessable Entity" : "", headers: { "Content-Type": "application/json" } });
}

describe("api with the core", () => {
  beforeAll(loadTheModule);

  beforeEach(() => {
    auth.token.value = "secret";
  });

  afterEach(() => {
    auth.logout();
    localStorage.clear();
    vi.unstubAllGlobals();
  });

  it("names the errors of a refusal as the command line names them", async () => {
    const detail = [
      { loc: ["body", "workflow", "tasks", 0, "id"], msg: "Field required", type: "missing" },
      { loc: ["body", "group"], msg: "Input should be a valid string", type: "string_type" },
    ];
    vi.stubGlobal("fetch", vi.fn<typeof fetch>().mockResolvedValue(json({ detail }, 422)));
    const error = await api.validate({ name: "w", tasks: [] } as never).catch((reason: unknown) => reason);
    expect(error).toBeInstanceOf(ApiError);
    expect(error).toMatchObject({
      status: 422,
      message: "body.workflow.tasks.0.id: Field required; body.group: Input should be a valid string",
    });
  });

  it("keeps the detail of a refusal of one message", async () => {
    vi.stubGlobal("fetch", vi.fn<typeof fetch>().mockResolvedValue(json({ detail: "run 'x' has ended: failed" }, 409)));
    await expect(api.cancel("x")).rejects.toMatchObject({ status: 409, message: "run 'x' has ended: failed" });
  });

  it("submits the body the command line submits", async () => {
    const summary = { id: "r", state: "submitting" };
    const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(json(summary, 201));
    vi.stubGlobal("fetch", fetchMock);
    const workflow = { name: "w", split: "fastest", tasks: [] } as never;
    await expect(api.submit(workflow, [], "g")).resolves.toEqual(summary);
    const body = JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body)) as unknown;
    expect(body).toEqual({ workflow, sources: [], group: "g", split: null, reserve: null, local_commands: null });
  });
});
