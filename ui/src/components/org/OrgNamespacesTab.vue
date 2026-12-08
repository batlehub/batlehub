<script setup lang="ts">
import { computed, ref } from "vue";
import { useI18n } from "vue-i18n";
import { detachOrgNamespace } from "@/client/sdk.gen";
import type { OrgDto, OrgNamespaceDto, RegistryInfo } from "@/client/types.gen";
import { extractMessage } from "@/composables/useApi";
import { operatorMarker } from "@/config/orgRoles";
import { Button } from "@/components/ui/button";
import { DestructiveConfirm } from "@/components/ui/destructive-confirm";
import { EmptyState } from "@/components/ui/empty-state";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";

const props = defineProps<{ org: OrgDto; registries: RegistryInfo[]; canManage: boolean }>();
const emit = defineEmits<{ attach: []; changed: [] }>();

const { t } = useI18n();

/** §4.3's warning where the owner looks: `null` when the server gave no facts. */
function status(ns: OrgNamespaceDto): string | null {
  if (!ns.operator) return null;
  const marker = operatorMarker(ns.operator);
  return marker ? `⚠ ${t(marker)}` : t("org.namespaces.ok");
}
const showStatus = computed(() => props.org.namespaces.some((ns) => ns.operator));

/** The setup guide's recipe for the registry's client, `/setup#<type>`. */
const setupPath = (registry: string) => {
  const type = props.registries.find((r) => r.name === registry)?.type;
  return type ? `/setup#${type}` : "/setup";
};

const target = ref<OrgNamespaceDto | null>(null);
const detaching = ref(false);
const detachError = ref<string | null>(null);

async function confirmDetach() {
  const ns = target.value;
  if (!ns) return;
  detaching.value = true;
  detachError.value = null;
  try {
    const { error: apiErr } = await detachOrgNamespace({
      path: { slug: props.org.slug, registry: ns.registry, prefix: ns.prefix },
    });
    if (apiErr) {
      detachError.value = extractMessage(apiErr);
      return;
    }
    target.value = null;
    emit("changed");
  } catch (e) {
    detachError.value = extractMessage(e);
  } finally {
    detaching.value = false;
  }
}
</script>

<template>
  <div class="space-y-4">
    <div v-if="canManage && org.namespaces.length" class="flex justify-end">
      <Button size="sm" @click="emit('attach')">{{ t("org.empty.attach") }}</Button>
    </div>

    <EmptyState
      v-if="!org.namespaces.length"
      :title="t('org.empty.title')"
      :description="t('org.empty.body')"
    >
      <template v-if="canManage" #action>
        <Button size="sm" @click="emit('attach')">{{ t("org.empty.attach") }}</Button>
      </template>
    </EmptyState>

    <Table v-else :label="t('org.tabs.namespaces')">
      <TableHeader>
        <TableRow>
          <TableHead>{{ t("common.registry") }}</TableHead>
          <TableHead>{{ t("common.prefix") }}</TableHead>
          <TableHead v-if="showStatus">{{ t("org.namespaces.status") }}</TableHead>
          <TableHead>{{ t("org.namespaces.setup") }}</TableHead>
          <TableHead v-if="canManage" class="text-right">{{ t("common.actions") }}</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        <TableRow v-for="ns in org.namespaces" :key="`${ns.registry}/${ns.prefix}`">
          <TableCell class="font-mono text-xs">{{ ns.registry }}</TableCell>
          <TableCell class="font-mono text-sm">{{ ns.prefix }}</TableCell>
          <TableCell v-if="showStatus" class="text-sm">{{ status(ns) }}</TableCell>
          <TableCell>
            <Button as-child variant="outline" size="sm">
              <RouterLink :to="setupPath(ns.registry)">{{
                t("org.namespaces.showSnippet")
              }}</RouterLink>
            </Button>
          </TableCell>
          <TableCell v-if="canManage" class="text-right">
            <Button
              variant="outline"
              size="sm"
              :aria-label="t('org.namespaces.detachOne', { ns: `${ns.registry}/${ns.prefix}` })"
              @click="
                target = ns;
                detachError = null;
              "
            >
              {{ t("org.namespaces.detach") }}
            </Button>
          </TableCell>
        </TableRow>
      </TableBody>
    </Table>

    <DestructiveConfirm
      :open="target !== null"
      :action="t('org.namespaces.detach')"
      :count="1"
      :item-noun="t('org.namespaces.noun')"
      :scope="target ? `${target.registry}/${target.prefix}` : ''"
      :consequence="t('org.namespaces.detachConsequence', { prefix: target?.prefix ?? '' })"
      reversible
      :loading="detaching"
      :error="detachError"
      @update:open="(v: boolean) => !v && (target = null)"
      @confirm="confirmDetach"
    />
  </div>
</template>
