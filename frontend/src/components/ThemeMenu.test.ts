import { mount } from "@vue/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import { applyTheme, theme, THEME_STORAGE_KEY } from "../theme";
import ThemeMenu from "./ThemeMenu.vue";

const root = document.documentElement;

afterEach(() => {
  theme.value = "system";
  localStorage.clear();
});

async function choose(choice: string) {
  const menu = mount(ThemeMenu, { attachTo: document.body });
  await menu.get("[data-theme-button]").trigger("click");
  await menu.get(`[data-theme-choice="${choice}"]`).trigger("click");
  return menu;
}

describe("ThemeMenu", () => {
  it("follows the system until a theme is chosen", () => {
    expect(theme.value).toBe("system");
    expect(root.dataset.theme).toBeUndefined();
    expect(mount(ThemeMenu).get("[data-theme-button]").attributes("aria-label")).toBe("Theme: system");
  });

  it("offers light, dark and the system, the chosen one checked", async () => {
    const menu = mount(ThemeMenu);
    expect(menu.find("[data-theme-menu]").exists()).toBe(false);
    await menu.get("[data-theme-button]").trigger("click");
    expect(menu.get("[data-theme-button]").attributes("aria-expanded")).toBe("true");
    const items = menu.findAll("[role=menuitemradio]");
    expect(items.map((item) => item.text())).toEqual(["Light", "Dark", "System"]);
    expect(items.map((item) => item.attributes("aria-checked"))).toEqual(["false", "false", "true"]);
  });

  it("sets and remembers a chosen theme, and forgets it for the system", async () => {
    const menu = await choose("dark");
    expect(root.dataset.theme).toBe("dark");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("dark");
    expect(menu.find("[data-theme-menu]").exists()).toBe(false);
    expect(menu.get("[data-theme-button]").attributes("aria-label")).toBe("Theme: dark");
    expect(document.activeElement).toBe(menu.get("[data-theme-button]").element);
    menu.unmount();

    (await choose("light")).unmount();
    expect(root.dataset.theme).toBe("light");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");

    (await choose("system")).unmount();
    expect(root.dataset.theme).toBeUndefined();
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBeNull();
  });

  it("applies a theme when the storage of the browser is disabled", async () => {
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("disabled", "SecurityError");
    });
    (await choose("dark")).unmount();
    expect(root.dataset.theme).toBe("dark");
  });

  it("follows a choice made in another tab", () => {
    localStorage.setItem(THEME_STORAGE_KEY, "light");
    window.dispatchEvent(new StorageEvent("storage", { key: THEME_STORAGE_KEY }));
    expect(theme.value).toBe("light");
    expect(root.dataset.theme).toBe("light");
  });

  it("closes the menu on Escape", async () => {
    const menu = mount(ThemeMenu);
    await menu.get("[data-theme-button]").trigger("click");
    await menu.get("[data-theme-menu]").trigger("keydown", { key: "Escape" });
    expect(menu.find("[data-theme-menu]").exists()).toBe(false);
  });
});

describe("applyTheme", () => {
  it("marks the root of a chosen scheme, none for the system", () => {
    const element = document.createElement("html");
    applyTheme("dark", element);
    expect(element.dataset.theme).toBe("dark");
    applyTheme("system", element);
    expect(element.dataset.theme).toBeUndefined();
  });
});
