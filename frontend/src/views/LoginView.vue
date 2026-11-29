<!-- The login: the token is checked with `/me`, then the page the login interrupted opens. -->
<script setup lang="ts">
import { computed, ref } from "vue";
import { useRoute, useRouter } from "vue-router";
import { ApiError } from "../api/client";
import { auth } from "../auth";
import LogoMark from "../components/LogoMark.vue";
import ThemeMenu from "../components/ThemeMenu.vue";

const route = useRoute();
const router = useRouter();

const token = ref("");
const error = ref<string | null>(null);
const busy = ref(false);
const canSubmit = computed(() => token.value.trim() !== "" && !busy.value);

/** The page to open after the login: `?next=` if it is a path of the app, else the executions. */
function next(): string {
  const value = route.query.next;
  return typeof value === "string" && value.startsWith("/") ? value : "/";
}

function describe(reason: unknown): string {
  if (reason instanceof ApiError) {
    return reason.status === 401 ? "The token was not accepted." : `The service answered with an error: ${reason.message}`;
  }
  return "The service cannot be reached.";
}

async function submit(): Promise<void> {
  if (!canSubmit.value) return;
  busy.value = true;
  error.value = null;
  try {
    await auth.login(token.value);
    await router.push(next());
  } catch (reason) {
    error.value = describe(reason);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <main class="relative flex h-full justify-center bg-surface-soft px-4 pt-[20vh]">
    <div class="absolute top-2.5 right-3"><ThemeMenu /></div>
    <div class="w-full max-w-sm">
      <div class="mb-4 flex items-center justify-center gap-2">
        <LogoMark />
        <span class="text-sm font-semibold">simrun</span>
      </div>
      <form class="rounded-xl border border-line bg-surface p-6 shadow-sm" @submit.prevent="submit">
        <h1 class="text-base font-semibold text-fg">Sign in</h1>
        <p class="mt-1 text-sm text-fg-muted">Enter the token the service gave you.</p>
        <!-- the user name of the token for a password manager, which a form of a password should have -->
        <input type="text" name="username" autocomplete="username" value="simrun" hidden aria-hidden="true" tabindex="-1" />
        <label for="token" class="mt-5 block text-xs font-medium text-fg-2">Token</label>
        <input
          id="token"
          v-model="token"
          name="token"
          type="password"
          autocomplete="current-password"
          spellcheck="false"
          autofocus
          class="mt-1.5 block w-full rounded-lg border border-line px-3 py-2 font-mono text-sm shadow-sm outline-none placeholder:text-fg-subtle focus:border-accent-mark focus:ring-2 focus:ring-accent-line aria-invalid:border-danger-line-strong aria-invalid:focus:border-danger-line-strong aria-invalid:focus:ring-danger-line"
          :aria-invalid="error !== null"
          aria-describedby="token-error"
        />
        <p v-if="error" id="token-error" role="alert" class="mt-2 text-sm text-danger">{{ error }}</p>
        <button
          type="submit"
          :disabled="!canSubmit"
          class="mt-5 w-full rounded-lg bg-accent-solid px-3 py-2 text-sm font-medium text-on-solid shadow-sm hover:bg-accent-solid-hover disabled:cursor-not-allowed disabled:opacity-50"
        >
          {{ busy ? "Signing in..." : "Sign in" }}
        </button>
      </form>
    </div>
  </main>
</template>
