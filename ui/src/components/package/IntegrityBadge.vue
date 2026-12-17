<script setup lang="ts">
import { computed } from "vue";
import { useI18n } from "vue-i18n";
import { CircleCheck, CircleX, LoaderCircle } from "@lucide/vue";

import type { IntegrityDto } from "@/client/types.gen";
import { Badge } from "@/components/ui/badge";
import type { BadgeVariant } from "@/lib/badge-variants";

/**
 * The integrity check of a Hugging Face Xet file (RFC 0058 §4.5): its own
 * badge beside `ScanBadge`, never merged into it, because the two fail for
 * different reasons and are acted on by different people. No `integrity`
 * draws nothing.
 */
const props = defineProps<{ integrity?: IntegrityDto | null }>();

const { t } = useI18n();

const view = computed(() => {
  const i = props.integrity;
  if (!i) return null;
  const help = t("integrityBadge.file", { file: i.file });
  const progress = i.progress ?? 0;
  switch (i.state) {
    case "verifying":
      return {
        label: t("integrityBadge.verifying", { progress }),
        help,
        variant: "outline" as BadgeVariant,
        icon: LoaderCircle,
      };
    case "auditing":
      return {
        label: t("integrityBadge.auditing", { progress }),
        help,
        variant: "outline" as BadgeVariant,
        icon: LoaderCircle,
      };
    case "xet_hash_mismatch":
      return {
        label: t("integrityBadge.xetHashMismatch"),
        help,
        variant: "destructive" as BadgeVariant,
        icon: CircleX,
      };
    case "sha256_mismatch":
      return {
        label: t("integrityBadge.sha256Mismatch"),
        help,
        variant: "destructive" as BadgeVariant,
        icon: CircleX,
      };
    default:
      return {
        label: t("integrityBadge.verified"),
        help,
        variant: "secondary" as BadgeVariant,
        icon: CircleCheck,
      };
  }
});
</script>

<template>
  <Badge
    v-if="view"
    :variant="view.variant"
    class="gap-1 whitespace-normal text-xs"
    :title="view.help"
    :aria-label="`${view.label} — ${view.help}`"
    data-testid="integrity-badge"
    :data-state="integrity?.state"
  >
    <component :is="view.icon" class="h-3 w-3 shrink-0" aria-hidden="true" />
    {{ view.label }}
  </Badge>
</template>
