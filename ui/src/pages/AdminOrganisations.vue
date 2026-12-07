<script setup lang="ts">
import { computed, ref } from "vue";
import { useI18n } from "vue-i18n";
import { adminListOrgs, handoverOrg } from "@/client/sdk.gen";
import type { OrgCountResponse, OrgDto } from "@/client/types.gen";
import { extractMessage, useApi } from "@/composables/useApi";
import { useAuth } from "@/composables/useAuth";
import { formatDay } from "@/lib/format";
import { operatorMarker } from "@/config/orgRoles";
import ConfirmDialog from "@/components/ConfirmDialog.vue";
import { Alert } from "@/components/ui/alert";
import { AsyncState } from "@/components/ui/async-state";
import { Button } from "@/components/ui/button";
import { PageHeader } from "@/components/ui/page-header";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import CreateOrgDialog from "@/components/org/CreateOrgDialog.vue";

const { t } = useI18n();
const { token } = useAuth();

const { data, loading, error, reload } = useApi<OrgDto[]>(
  () => adminListOrgs() as Promise<{ data?: unknown; error?: unknown }>,
  [token],
);

/** §2.P's P3 worklist: the organisations nobody runs yet. */
const ownerless = computed(() => (data.value ?? []).filter((o) => o.owners === 0).length);

const orgPath = (slug: string, tab?: string) =>
  tab ? `/orgs/${encodeURIComponent(slug)}?tab=${tab}` : `/orgs/${encodeURIComponent(slug)}`;

const createOpen = ref(false);

const handoverTarget = ref<OrgDto | null>(null);
const handingOver = ref(false);
const handoverError = ref<string | null>(null);
const notice = ref<string | null>(null);

async function confirmHandover() {
  const org = handoverTarget.value;
  if (!org) return;
  handingOver.value = true;
  handoverError.value = null;
  try {
    const { data: res, error: apiErr } = await handoverOrg({ path: { slug: org.slug } });
    if (apiErr) {
      handoverError.value = extractMessage(apiErr);
      return;
    }
    const count = (res as OrgCountResponse).count;
    notice.value = t("adminOrgs.handedOver", { count, slug: org.slug }, count);
    handoverTarget.value = null;
    reload();
  } catch (e) {
    handoverError.value = extractMessage(e);
  } finally {
    handingOver.value = false;
  }
}
</script>

<template>
  <div class="space-y-6">
    <PageHeader :title="t('adminOrgs.title')" :description="t('adminOrgs.description')">
      <template #actions>
        <Button size="sm" @click="createOpen = true">{{ t("adminOrgs.create") }}</Button>
      </template>
    </PageHeader>

    <Alert v-if="ownerless > 0" data-testid="ownerless-banner">
      {{ t("adminOrgs.ownerless", { n: ownerless }, ownerless) }}
    </Alert>
    <output v-if="notice" class="block text-sm">{{ notice }}</output>

    <AsyncState
      :loading="loading && !data"
      :error="error"
      :empty="!data?.length"
      :empty-message="t('adminOrgs.empty')"
      :on-retry="reload"
    >
      <Table :label="t('adminOrgs.title')">
        <TableHeader>
          <TableRow>
            <TableHead>{{ t("adminOrgs.slug") }}</TableHead>
            <TableHead class="text-right">{{ t("adminOrgs.owners") }}</TableHead>
            <TableHead>{{ t("org.tabs.namespaces") }}</TableHead>
            <TableHead class="text-right">{{ t("org.tabs.packages") }}</TableHead>
            <TableHead>{{ t("adminOrgs.created") }}</TableHead>
            <TableHead class="text-right">{{ t("common.actions") }}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          <TableRow v-for="o in data" :key="o.slug">
            <TableCell class="font-mono text-sm">
              <RouterLink :to="orgPath(o.slug)" class="hover:underline underline-offset-[3px]">{{
                o.slug
              }}</RouterLink>
            </TableCell>
            <TableCell class="text-right font-mono text-sm tabular-nums">{{
              o.owners ? o.owners : "—"
            }}</TableCell>
            <TableCell class="font-mono text-xs">
              <span v-for="ns in o.namespaces" :key="`${ns.registry}/${ns.prefix}`" class="block">
                {{ ns.registry }}/{{ ns.prefix }}
                <!-- §4.3: the Namespaces tab's marker, for P3 here too. -->
                <span
                  v-if="ns.operator && operatorMarker(ns.operator)"
                  class="ml-2 font-sans text-copper"
                  >⚠ {{ t(operatorMarker(ns.operator) ?? "") }}</span
                >
              </span>
              <!-- §13: owner rows a migration left; the hand-over removes them. -->
              <span
                v-if="o.owner_rows_left"
                class="block font-sans text-sm text-muted-foreground"
                >{{ t("adminOrgs.keepOwners", { n: o.owner_rows_left }, o.owner_rows_left) }}</span
              >
            </TableCell>
            <TableCell class="text-right font-mono text-sm tabular-nums">{{
              o.package_count ?? "—"
            }}</TableCell>
            <TableCell class="text-sm">{{
              o.migrated ? t("adminOrgs.migrated") : formatDay(o.created_at)
            }}</TableCell>
            <TableCell class="text-right">
              <div class="flex flex-wrap justify-end gap-2">
                <Button v-if="o.owners === 0" as-child size="sm">
                  <RouterLink :to="orgPath(o.slug, 'members')">{{
                    t("adminOrgs.addOwner")
                  }}</RouterLink>
                </Button>
                <Button
                  v-if="o.owner_rows_left"
                  variant="outline"
                  size="sm"
                  @click="
                    handoverTarget = o;
                    handoverError = null;
                  "
                >
                  {{ t("adminOrgs.handover") }}
                </Button>
              </div>
            </TableCell>
          </TableRow>
        </TableBody>
      </Table>
    </AsyncState>

    <CreateOrgDialog v-model:open="createOpen" />

    <ConfirmDialog
      :open="handoverTarget !== null"
      :title="t('adminOrgs.handoverTitle', { slug: handoverTarget?.slug ?? '' })"
      :description="t('adminOrgs.handoverBody')"
      :confirm-label="t('adminOrgs.handover')"
      :loading="handingOver"
      :error="handoverError"
      @update:open="(v: boolean) => !v && (handoverTarget = null)"
      @confirm="confirmHandover"
    />
  </div>
</template>
