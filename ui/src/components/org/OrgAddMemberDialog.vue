<script setup lang="ts">
import { computed, ref, toRef, watch } from "vue";
import { useI18n } from "vue-i18n";
import { setOrgMember } from "@/client/sdk.gen";
import { extractMessage } from "@/composables/useApi";
import { useOrgSubjectSuggestions } from "@/composables/useSuggestions";
import { ORG_ROLES, type OrgRole } from "@/config/orgRoles";
import { Dialog } from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Combobox } from "@/components/ui/combobox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select } from "@/components/ui/select";

const props = defineProps<{ open: boolean; slug: string }>();
const emit = defineEmits<{ "update:open": [boolean]; added: [] }>();

const { t } = useI18n();

const kind = ref<"user" | "group">("user");
const who = ref("");
const role = ref<OrgRole>("maintainer");
const saving = ref(false);
const error = ref<string | null>(null);

watch(
  () => props.open,
  (open) => {
    if (open) {
      kind.value = "user";
      who.value = "";
      role.value = "maintainer";
      error.value = null;
    }
  },
);
watch(kind, () => (who.value = ""));

// Only users are looked up: groups are recorded nowhere (§4.4), so a group is typed.
const suggestions = useOrgSubjectSuggestions(
  toRef(() => props.slug),
  toRef(() => (kind.value === "user" ? who.value : "")),
);

const roleOptions = computed(() => ORG_ROLES.map((r) => ({ value: r.value, label: t(r.label) })));
const roleHint = computed(() => t(ORG_ROLES.find((r) => r.value === role.value)?.hint ?? ""));

/** The stored subject spelling; the kind prefix is added when the owner left it out. */
const subject = computed(() => {
  const typed = who.value.trim();
  return typed.startsWith(`${kind.value}:`) ? typed : `${kind.value}:${typed}`;
});

async function submit() {
  if (!who.value.trim()) return;
  saving.value = true;
  error.value = null;
  try {
    const { error: apiErr } = await setOrgMember({
      path: { slug: props.slug, subject: subject.value },
      body: { role: role.value },
    });
    if (apiErr) {
      error.value = extractMessage(apiErr);
      return;
    }
    emit("update:open", false);
    emit("added");
  } catch (e) {
    error.value = extractMessage(e);
  } finally {
    saving.value = false;
  }
}
</script>

<template>
  <Dialog :open="open" @update:open="emit('update:open', $event)">
    <template #title>{{ t("org.addMember.title") }}</template>
    <form class="space-y-4" @submit.prevent="submit">
      <fieldset class="space-y-2">
        <legend class="text-sm font-medium">{{ t("org.members.kind") }}</legend>
        <div class="flex gap-4 text-sm">
          <label class="flex items-center gap-2">
            <input v-model="kind" type="radio" name="org-member-kind" value="user" />
            {{ t("org.addMember.user") }}
          </label>
          <label class="flex items-center gap-2">
            <input v-model="kind" type="radio" name="org-member-kind" value="group" />
            {{ t("org.addMember.group") }}
          </label>
        </div>
      </fieldset>
      <div class="space-y-2">
        <Label for="org-member-who">{{ t("org.addMember.who") }}</Label>
        <Combobox
          v-if="kind === 'user'"
          id="org-member-who"
          v-model="who"
          :options="suggestions.options.value"
          :loading="suggestions.loading.value"
          :placeholder="t('org.addMember.userPlaceholder')"
        />
        <Input
          v-else
          id="org-member-who"
          v-model="who"
          class="font-mono"
          :placeholder="t('org.addMember.groupPlaceholder')"
          autocomplete="off"
        />
      </div>
      <div class="space-y-2">
        <Label for="org-member-role">{{ t("org.members.role") }}</Label>
        <div class="flex flex-wrap items-center gap-3">
          <Select id="org-member-role" v-model="role" :options="roleOptions" class="w-44" />
          <span id="org-member-role-hint" class="text-sm text-muted-foreground">{{
            roleHint
          }}</span>
        </div>
      </div>
      <p v-if="error" role="alert" class="text-sm text-destructive">{{ error }}</p>
      <div class="flex justify-end gap-2">
        <Button type="button" variant="outline" size="sm" @click="emit('update:open', false)">
          {{ t("common.cancel") }}
        </Button>
        <Button type="submit" size="sm" :disabled="saving || !who.trim()">
          {{ saving ? t("org.addMember.adding") : t("org.addMember.submit") }}
        </Button>
      </div>
    </form>
  </Dialog>
</template>
