<script setup lang="ts">
import { ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { useRouter } from "vue-router";
import { createOrg } from "@/client/sdk.gen";
import type { OrgDto } from "@/client/types.gen";
import { extractMessage } from "@/composables/useApi";
import { Dialog } from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

const props = defineProps<{ open: boolean }>();
const emit = defineEmits<{ "update:open": [boolean] }>();

const { t } = useI18n();
const router = useRouter();

const slug = ref("");
const name = ref("");
const description = ref("");
const saving = ref(false);
const error = ref<string | null>(null);

watch(
  () => props.open,
  (open) => {
    if (open) {
      slug.value = name.value = description.value = "";
      error.value = null;
    }
  },
);

async function submit() {
  if (!slug.value.trim()) return;
  saving.value = true;
  error.value = null;
  try {
    const { data, error: apiErr } = await createOrg({
      body: {
        slug: slug.value.trim(),
        name: name.value.trim() || null,
        description: description.value.trim(),
      },
    });
    if (apiErr) {
      error.value = extractMessage(apiErr);
      return;
    }
    emit("update:open", false);
    await router.push(`/orgs/${encodeURIComponent((data as OrgDto).slug)}`);
  } catch (e) {
    error.value = extractMessage(e);
  } finally {
    saving.value = false;
  }
}
</script>

<template>
  <Dialog :open="open" @update:open="emit('update:open', $event)">
    <template #title>{{ t("org.create.title") }}</template>
    <form class="space-y-4" @submit.prevent="submit">
      <div class="space-y-2">
        <Label for="org-create-slug">{{ t("org.create.slug") }}</Label>
        <Input
          id="org-create-slug"
          v-model="slug"
          class="font-mono"
          autocomplete="off"
          aria-describedby="org-create-slug-hint"
          required
        />
        <p id="org-create-slug-hint" class="text-xs text-muted-foreground">
          {{ t("org.create.slugHint") }}
        </p>
      </div>
      <div class="space-y-2">
        <Label for="org-create-name">{{ t("org.settings.name") }}</Label>
        <Input id="org-create-name" v-model="name" maxlength="100" />
      </div>
      <div class="space-y-2">
        <Label for="org-create-description">{{ t("org.settings.description") }}</Label>
        <Input id="org-create-description" v-model="description" maxlength="1000" />
      </div>
      <p v-if="error" role="alert" class="text-sm text-destructive">{{ error }}</p>
      <div class="flex justify-end gap-2">
        <Button type="button" variant="outline" size="sm" @click="emit('update:open', false)">
          {{ t("common.cancel") }}
        </Button>
        <Button type="submit" size="sm" :disabled="saving || !slug.trim()">
          {{ saving ? t("org.create.creating") : t("org.create.submit") }}
        </Button>
      </div>
    </form>
  </Dialog>
</template>
