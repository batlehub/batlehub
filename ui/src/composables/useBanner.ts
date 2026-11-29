import { onMounted, onUnmounted, ref, type Ref } from "vue";
import { getBanner, type GlobalBanner } from "@/client";

export type { GlobalBanner };

const POLL_INTERVAL_MS = 30_000;

export function useBanner(): { banner: Ref<GlobalBanner | null> } {
  const banner = ref<GlobalBanner | null>(null);
  let timer: ReturnType<typeof setInterval> | null = null;

  async function fetchBanner() {
    try {
      const { data, error } = await getBanner();
      // a non-2xx keeps the banner already shown, as a network error does
      if (!error) banner.value = data ?? null;
    } catch {
      // ignore network errors — the banner is non-critical
    }
  }

  onMounted(() => {
    void fetchBanner();
    timer = setInterval(() => void fetchBanner(), POLL_INTERVAL_MS);
  });

  onUnmounted(() => {
    if (timer !== null) clearInterval(timer);
  });

  return { banner };
}
