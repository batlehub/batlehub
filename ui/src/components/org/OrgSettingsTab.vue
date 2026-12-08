<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { useRouter } from "vue-router";
import { applyOrgVisibility, deleteOrg, editOrg } from "@/client/sdk.gen";
import type { EditOrgRequest, OrgCountResponse, OrgDto, Visibility } from "@/client/types.gen";
import { extractMessage } from "@/composables/useApi";
import { VISIBILITY_OPTIONS, visibilityShortLabel } from "@/config/visibility";
import ConfirmDialog from "@/components/ConfirmDialog.vue";
import { Button } from "@/components/ui/button";
import { DestructiveConfirm } from "@/components/ui/destructive-confirm";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

const props = defineProps<{ org: OrgDto }>();
const emit = defineEmits<{ changed: [] }>();

const { t } = useI18n();
const router = useRouter();

const name = ref("");
const description = ref("");
const visibility = ref<Visibility | null>(null);
watch(
  () => props.org,
  (org) => {
    name.value = org.name;
    description.value = org.description;
    visibility.value = org.default_visibility ?? null;
  },
  { immediate: true },
);

/**
 * §4.2: the narrowest operator floor over the attached namespaces; an option
 * wider than it is shown disabled with the reason. `null` while the server
 * gave no operator facts (no namespace, or not this caller's to see).
 */
const floorIndex = computed(() => {
  const floors = props.org.namespaces.flatMap((ns) =>
    ns.operator
      ? [VISIBILITY_OPTIONS.findIndex((o) => o.value === ns.operator?.visibility_floor)]
      : [],
  );
  return floors.length ? Math.max(...floors) : null;
});
const tooWide = (index: number) => floorIndex.value !== null && index < floorIndex.value;
const floorLabel = computed(() => {
  const o = floorIndex.value === null ? undefined : VISIBILITY_OPTIONS[floorIndex.value];
  return o ? t(o.shortLabel) : "";
});

/** §4.5 *Set in config (read-only)*: one line per namespace, as the operator wrote it. */
const configLines = computed(() =>
  props.org.namespaces.flatMap((ns) => {
    const op = ns.operator;
    if (!op) return [];
    const parts = [
      t("org.settings.configFloor", { floor: t(visibilityShortLabel(op.visibility_floor)) }),
    ];
    if (op.rules.length) parts.push(t("org.settings.configRules", { rules: op.rules.join(", ") }));
    parts.push(op.sealed ? `⚠ ${t("org.namespaces.sealed")}` : t("org.settings.notSealed"));
    if (op.org_grants_off) parts.push(`⚠ ${t("org.namespaces.rolesOff")}`);
    return [{ key: `${ns.registry}/${ns.prefix}`, text: parts.join(" · ") }];
  }),
);

const saving = ref(false);
// One live region for the form: the §4.5 refusals (a default wider than the
// operator's floor is a 422 naming it) and the confirmations alike.
const error = ref<string | null>(null);
const notice = ref<string | null>(null);

async function save() {
  saving.value = true;
  error.value = notice.value = null;
  try {
    // Only what changed: the server checks a default visibility against the
    // operator's floor, and an unchanged one wider than a later floor must not
    // refuse a name or description edit.
    const body: EditOrgRequest = {};
    if (name.value.trim() !== props.org.name) body.name = name.value.trim();
    if (description.value.trim() !== props.org.description)
      body.description = description.value.trim();
    if (visibility.value !== (props.org.default_visibility ?? null))
      body.default_visibility = visibility.value;
    const { error: apiErr } = await editOrg({ path: { slug: props.org.slug }, body });
    if (apiErr) {
      error.value = extractMessage(apiErr);
      return;
    }
    notice.value = t("org.settings.saved");
    emit("changed");
  } catch (e) {
    error.value = extractMessage(e);
  } finally {
    saving.value = false;
  }
}

const applyOpen = ref(false);
const applying = ref(false);
const applyError = ref<string | null>(null);

async function confirmApply() {
  applying.value = true;
  applyError.value = null;
  try {
    const { data, error: apiErr } = await applyOrgVisibility({ path: { slug: props.org.slug } });
    if (apiErr) {
      applyError.value = extractMessage(apiErr);
      return;
    }
    applyOpen.value = false;
    const count = (data as OrgCountResponse).count;
    error.value = null;
    notice.value = t("org.settings.applied", { count }, count);
    emit("changed");
  } catch (e) {
    applyError.value = extractMessage(e);
  } finally {
    applying.value = false;
  }
}

const deleteOpen = ref(false);
const deleting = ref(false);
const deleteError = ref<string | null>(null);

async function confirmDelete() {
  deleting.value = true;
  deleteError.value = null;
  try {
    const { error: apiErr } = await deleteOrg({ path: { slug: props.org.slug } });
    if (apiErr) {
      deleteError.value = extractMessage(apiErr);
      return;
    }
    deleteOpen.value = false;
    await router.push("/me/orgs");
  } catch (e) {
    deleteError.value = extractMessage(e);
  } finally {
    deleting.value = false;
  }
}
</script>

<template>
  <div class="max-w-2xl space-y-6">
    <form class="space-y-4" @submit.prevent="save">
      <div class="space-y-2">
        <Label for="org-settings-name">{{ t("org.settings.name") }}</Label>
        <Input id="org-settings-name" v-model="name" maxlength="100" />
      </div>
      <div class="space-y-2">
        <Label for="org-settings-description">{{ t("org.settings.description") }}</Label>
        <Input id="org-settings-description" v-model="description" maxlength="1000" />
      </div>
      <fieldset class="space-y-2">
        <legend class="text-sm font-medium">{{ t("org.settings.defaultVisibility") }}</legend>
        <label
          v-for="(o, i) in VISIBILITY_OPTIONS"
          :key="o.value"
          class="flex items-center gap-2 text-sm"
          :class="{ 'text-muted-foreground': tooWide(i) }"
        >
          <input
            v-model="visibility"
            type="radio"
            name="org-default-visibility"
            :value="o.value"
            :disabled="tooWide(i)"
          />
          {{ t(o.shortLabel) }}
          <span v-if="tooWide(i)" class="text-xs">{{
            t("org.settings.floorDisabled", { floor: floorLabel })
          }}</span>
        </label>
        <!-- Unset is a state of its own: saving it sends `null`, which clears (§4.4). -->
        <label class="flex items-center gap-2 text-sm">
          <input v-model="visibility" type="radio" name="org-default-visibility" :value="null" />
          {{ t("org.settings.notSet") }}
        </label>
        <p class="text-xs text-muted-foreground">{{ t("org.settings.floorNote") }}</p>
      </fieldset>
      <div class="flex flex-wrap gap-2">
        <Button type="submit" size="sm" :disabled="saving">
          {{ saving ? t("org.settings.saving") : t("org.settings.save") }}
        </Button>
        <Button
          type="button"
          variant="outline"
          size="sm"
          :disabled="!org.default_visibility"
          @click="
            applyOpen = true;
            applyError = null;
          "
        >
          {{ t("org.settings.apply") }}
        </Button>
      </div>
      <div aria-live="polite">
        <p v-if="error" role="alert" class="text-sm text-destructive">{{ error }}</p>
        <p v-else-if="notice" class="text-sm">{{ notice }}</p>
      </div>
    </form>

    <section v-if="configLines.length" class="space-y-1" data-testid="org-config">
      <h3 class="text-sm font-medium">{{ t("org.settings.config") }}</h3>
      <p v-for="line in configLines" :key="line.key" class="text-sm">
        <span class="font-mono text-xs">{{ line.key }}</span>
        <span class="ml-3 text-muted-foreground">{{ line.text }}</span>
      </p>
    </section>

    <div class="border-t border-rule-soft pt-4 space-y-2">
      <Button
        variant="destructive"
        size="sm"
        :disabled="org.namespaces.length > 0"
        :aria-describedby="org.namespaces.length > 0 ? 'org-delete-blocked' : undefined"
        @click="
          deleteOpen = true;
          deleteError = null;
        "
      >
        {{ t("org.settings.delete") }}
      </Button>
      <p
        v-if="org.namespaces.length > 0"
        id="org-delete-blocked"
        class="text-xs text-muted-foreground"
      >
        {{ t("org.settings.detachFirst") }}
      </p>
    </div>

    <ConfirmDialog
      v-model:open="applyOpen"
      :title="t('org.settings.apply')"
      :description="t('org.settings.applyBody')"
      :confirm-label="t('org.settings.apply')"
      :loading="applying"
      :error="applyError"
      @confirm="confirmApply"
    />

    <DestructiveConfirm
      :open="deleteOpen"
      :action="t('org.settings.delete')"
      :count="1"
      :item-noun="t('org.noun')"
      :scope="org.slug"
      :confirm-name="org.slug"
      :consequence="t('org.settings.deleteConsequence')"
      :loading="deleting"
      :error="deleteError"
      @update:open="deleteOpen = $event"
      @confirm="confirmDelete"
    />
  </div>
</template>
