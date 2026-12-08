<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { attachOrgNamespace } from "@/client/sdk.gen";
import type { RegistryInfo } from "@/client/types.gen";
import { extractMessage } from "@/composables/useApi";
import { Dialog } from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select } from "@/components/ui/select";

const props = defineProps<{ open: boolean; slug: string; registries: RegistryInfo[] }>();
const emit = defineEmits<{ "update:open": [boolean]; attached: [] }>();

const { t } = useI18n();

// §4.2 rule 3: an organisation owns what is published here, so a proxy is refused.
const options = computed(() =>
  props.registries
    .filter((r) => r.mode === "local" || r.mode === "hybrid")
    .map((r) => ({ value: r.name, label: r.name })),
);

const registry = ref("");
const prefix = ref("");
const saving = ref(false);
const error = ref<string | null>(null);

watch(
  () => props.open,
  (open) => {
    if (open) {
      registry.value = options.value[0]?.value ?? "";
      prefix.value = "";
      error.value = null;
    }
  },
);

async function submit() {
  if (!registry.value || !prefix.value.trim()) return;
  saving.value = true;
  error.value = null;
  try {
    const { error: apiErr } = await attachOrgNamespace({
      path: { slug: props.slug },
      body: { registry: registry.value, prefix: prefix.value.trim() },
    });
    if (apiErr) {
      error.value = extractMessage(apiErr);
      return;
    }
    emit("update:open", false);
    emit("attached");
  } catch (e) {
    error.value = extractMessage(e);
  } finally {
    saving.value = false;
  }
}
</script>

<template>
  <Dialog :open="open" @update:open="emit('update:open', $event)">
    <template #title>{{ t("org.empty.attach") }}</template>
    <template #description>{{ t("org.attach.description") }}</template>
    <form class="space-y-4" @submit.prevent="submit">
      <p v-if="!options.length" class="text-sm text-muted-foreground">
        {{ t("org.attach.noRegistry") }}
      </p>
      <div class="space-y-2">
        <Label for="org-attach-registry">{{ t("common.registry") }}</Label>
        <Select id="org-attach-registry" v-model="registry" :options="options" />
      </div>
      <div class="space-y-2">
        <Label for="org-attach-prefix">{{ t("common.prefix") }}</Label>
        <Input
          id="org-attach-prefix"
          v-model="prefix"
          class="font-mono"
          placeholder="@acme"
          autocomplete="off"
          required
        />
      </div>
      <p v-if="error" role="alert" class="text-sm text-destructive">{{ error }}</p>
      <div class="flex justify-end gap-2">
        <Button type="button" variant="outline" size="sm" @click="emit('update:open', false)">
          {{ t("common.cancel") }}
        </Button>
        <Button type="submit" size="sm" :disabled="saving || !registry || !prefix.trim()">
          {{ saving ? t("org.attach.attaching") : t("org.attach.submit") }}
        </Button>
      </div>
    </form>
  </Dialog>
</template>
