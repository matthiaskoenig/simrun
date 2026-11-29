<!-- The choice of the theme, light, dark or the one of the system, a button with a menu in the top bar and on the login. -->
<script setup lang="ts">
import { computed, nextTick, ref } from "vue";
import type { IconName } from "../lib/icons";
import { THEME_CHOICES, theme, type ThemeChoice } from "../theme";
import AppIcon from "./AppIcon.vue";

const LOOK: Record<ThemeChoice, { label: string; icon: IconName }> = {
  light: { label: "Light", icon: "sun" },
  dark: { label: "Dark", icon: "moon" },
  system: { label: "System", icon: "monitor" },
};

const open = ref(false);
const button = ref<HTMLButtonElement | null>(null);
const current = computed(() => LOOK[theme.value]);

function choose(choice: ThemeChoice): void {
  theme.value = choice;
  close();
}

function close(): void {
  open.value = false;
  void nextTick(() => button.value?.focus());
}
</script>

<template>
  <div class="relative flex">
    <button
      ref="button"
      type="button"
      data-theme-button
      aria-haspopup="menu"
      :aria-expanded="open"
      :aria-label="`Theme: ${current.label.toLowerCase()}`"
      :title="`Theme: ${current.label.toLowerCase()}`"
      class="grid size-7 place-items-center rounded-md text-fg-muted hover:bg-surface-muted hover:text-fg"
      @click="open = !open"
    >
      <AppIcon :name="current.icon" class="size-4" />
    </button>
    <template v-if="open">
      <div class="fixed inset-0 z-10" aria-hidden="true" @click="open = false"></div>
      <div
        data-theme-menu
        role="menu"
        aria-label="Theme"
        class="absolute top-full right-0 z-20 mt-2 w-36 rounded-lg border border-line bg-surface p-1 text-sm shadow-lg"
        @keydown.esc="close"
      >
        <button
          v-for="choice in THEME_CHOICES"
          :key="choice"
          type="button"
          role="menuitemradio"
          :aria-checked="theme === choice"
          :data-theme-choice="choice"
          class="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left hover:bg-surface-muted"
          :class="theme === choice ? 'font-medium text-fg' : 'text-fg-2'"
          @click="choose(choice)"
        >
          <AppIcon :name="LOOK[choice].icon" class="size-4 shrink-0" :class="theme === choice ? 'text-accent' : 'text-fg-subtle'" />
          <span class="flex-1">{{ LOOK[choice].label }}</span>
          <AppIcon v-if="theme === choice" name="check" class="size-3.5 shrink-0 text-accent" />
        </button>
      </div>
    </template>
  </div>
</template>
