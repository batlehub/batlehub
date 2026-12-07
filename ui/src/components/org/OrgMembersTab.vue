<script setup lang="ts">
import { computed, ref } from "vue";
import { useI18n } from "vue-i18n";
import { listOrgMembers, removeOrgMember, setOrgMember } from "@/client/sdk.gen";
import type { OrgMemberDto } from "@/client/types.gen";
import { extractMessage, useApi } from "@/composables/useApi";
import { useAuth } from "@/composables/useAuth";
import { ORG_ROLES, displaySubject, orgRoleLabel } from "@/config/orgRoles";
import ConfirmDialog from "@/components/ConfirmDialog.vue";
import { AsyncState } from "@/components/ui/async-state";
import { Button } from "@/components/ui/button";
import { Select } from "@/components/ui/select";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import OrgAddMemberDialog from "./OrgAddMemberDialog.vue";

const props = defineProps<{ slug: string; canManage: boolean }>();
const emit = defineEmits<{ changed: [] }>();

const { t } = useI18n();
const { token } = useAuth();

const { data, loading, error, reload } = useApi<OrgMemberDto[]>(
  () =>
    listOrgMembers({ path: { slug: props.slug } }) as Promise<{ data?: unknown; error?: unknown }>,
  [token, computed(() => props.slug)],
);

const display = (m: OrgMemberDto) => displaySubject(m.subject);

const roleOptions = computed(() => ORG_ROLES.map((r) => ({ value: r.value, label: t(r.label) })));

// Refusals (the last owner, §4.3) land here, in a live region above the table.
const actionError = ref<string | null>(null);

function changed() {
  reload();
  emit("changed");
}

// Setting a migrated member's role, even to the one it has, is the confirmation
// that lets its role grant verbs (§15 decision 15).
async function setRole(m: OrgMemberDto, role: string) {
  if (role === m.role && !m.verbs_pending) return;
  actionError.value = null;
  try {
    const { error: apiErr } = await setOrgMember({
      path: { slug: props.slug, subject: m.subject },
      body: { role },
    });
    if (apiErr) actionError.value = extractMessage(apiErr);
  } catch (e) {
    actionError.value = extractMessage(e);
  }
  // Reloaded either way: a refused change must put the select back.
  changed();
}

const addOpen = ref(false);

const removeTarget = ref<OrgMemberDto | null>(null);
const removing = ref(false);
const removeError = ref<string | null>(null);

/**
 * §4.5: "revoke" never silently leaves access in place. The groups of this
 * organisation a live token of the user carries, each with its role; the
 * server knows no group a user carries only on a sign-in, so none is named.
 */
const keptThrough = computed(() =>
  (removeTarget.value?.via_groups ?? []).map((subject) => {
    const group = data.value?.find((m) => m.subject === subject);
    const name = displaySubject(subject);
    return group ? `${name} (${t(orgRoleLabel(group.role)).toLowerCase()})` : name;
  }),
);
const removeBody = computed(() => {
  const member = removeTarget.value ? display(removeTarget.value) : "";
  return keptThrough.value.length
    ? t("org.members.keepsAccess", { member, groups: keptThrough.value.join(", ") })
    : t("org.members.removeBody", { member });
});

async function confirmRemove() {
  const target = removeTarget.value;
  if (!target) return;
  removing.value = true;
  removeError.value = null;
  try {
    const { error: apiErr } = await removeOrgMember({
      path: { slug: props.slug, subject: target.subject },
    });
    if (apiErr) {
      removeError.value = extractMessage(apiErr);
      return;
    }
    removeTarget.value = null;
    changed();
  } catch (e) {
    removeError.value = extractMessage(e);
  } finally {
    removing.value = false;
  }
}
</script>

<template>
  <div class="space-y-4">
    <div v-if="canManage" class="flex justify-end">
      <Button size="sm" @click="addOpen = true">{{ t("org.members.add") }}</Button>
    </div>
    <p v-if="actionError" role="alert" class="text-sm text-destructive">{{ actionError }}</p>

    <AsyncState
      :loading="loading && !data"
      :error="error"
      :empty="!data?.length"
      :on-retry="reload"
    >
      <Table :label="t('org.tabs.members')">
        <TableHeader>
          <TableRow>
            <TableHead>{{ t("org.members.member") }}</TableHead>
            <TableHead>{{ t("org.members.kind") }}</TableHead>
            <TableHead>{{ t("org.members.role") }}</TableHead>
            <TableHead v-if="canManage" class="text-right">{{ t("common.actions") }}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          <TableRow v-for="m in data" :key="m.subject">
            <TableCell class="font-mono text-sm">{{ display(m) }}</TableCell>
            <TableCell class="text-sm">
              {{ m.kind === "group" ? t("org.members.kindGroup") : t("org.members.kindUser") }}
              <!-- §4.4: a group no token has carried may be a typo; a hint, not a refusal. -->
              <span
                v-if="m.seen === false"
                class="ml-2 text-xs text-muted-foreground"
                :title="t('org.members.notSeenHint')"
                >{{ t("org.members.notSeen") }}</span
              >
            </TableCell>
            <TableCell class="text-sm">
              <Select
                v-if="canManage"
                :model-value="m.role"
                :options="roleOptions"
                :aria-label="t('org.members.roleOf', { member: display(m) })"
                class="w-40"
                @update:model-value="setRole(m, $event)"
              />
              <template v-else>{{ t(orgRoleLabel(m.role)) }}</template>
              <span
                v-if="m.verbs_pending"
                class="ml-2 text-xs text-muted-foreground"
                :title="t('org.members.verbsPendingHint')"
                >{{ t("org.members.verbsPending") }}</span
              >
              <Button
                v-if="canManage && m.verbs_pending"
                variant="outline"
                size="sm"
                class="ml-2"
                :aria-label="t('org.members.confirmRoleOf', { member: display(m) })"
                @click="setRole(m, m.role)"
              >
                {{ t("org.members.confirmRole") }}
              </Button>
            </TableCell>
            <TableCell v-if="canManage" class="text-right">
              <Button
                variant="outline"
                size="sm"
                :aria-label="t('org.members.removeTitle', { member: display(m) })"
                @click="
                  removeTarget = m;
                  removeError = null;
                "
              >
                {{ t("org.members.remove") }}
              </Button>
            </TableCell>
          </TableRow>
        </TableBody>
      </Table>
    </AsyncState>

    <OrgAddMemberDialog v-if="canManage" v-model:open="addOpen" :slug="slug" @added="changed" />

    <ConfirmDialog
      :open="removeTarget !== null"
      :title="t('org.members.removeTitle', { member: removeTarget ? display(removeTarget) : '' })"
      :description="removeBody"
      :confirm-label="keptThrough.length ? t('org.members.removeAnyway') : t('org.members.remove')"
      destructive
      :loading="removing"
      :error="removeError"
      @update:open="(v: boolean) => !v && (removeTarget = null)"
      @confirm="confirmRemove"
    />
  </div>
</template>
