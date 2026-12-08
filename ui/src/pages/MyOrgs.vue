<script setup lang="ts">
import { ref } from "vue";
import { useI18n } from "vue-i18n";
import { myOrgs } from "@/client/sdk.gen";
import type { OrgDto } from "@/client/types.gen";
import { useApi } from "@/composables/useApi";
import { useAuth } from "@/composables/useAuth";
import { orgRoleLabel } from "@/config/orgRoles";
import { AsyncState } from "@/components/ui/async-state";
import { Button } from "@/components/ui/button";
import { EmptyState } from "@/components/ui/empty-state";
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
const { token, can } = useAuth();

const { data, loading, error, reload } = useApi<OrgDto[]>(
  () => myOrgs() as Promise<{ data?: unknown; error?: unknown }>,
  [token],
);

const createOpen = ref(false);
</script>

<template>
  <div class="space-y-6">
    <PageHeader as="h2" :title="t('myOrgs.title')">
      <template v-if="can('orgs:create') && data?.length" #actions>
        <Button size="sm" @click="createOpen = true">{{ t("myOrgs.create") }}</Button>
      </template>
    </PageHeader>

    <AsyncState
      :loading="loading && !data"
      :error="error"
      :empty="!data?.length"
      :on-retry="reload"
    >
      <template #empty>
        <!-- §4.5: replaces the old "you are not a member" card. -->
        <EmptyState :title="t('myOrgs.emptyTitle')" :description="t('myOrgs.emptyBody')">
          <template v-if="can('orgs:create')" #action>
            <Button size="sm" @click="createOpen = true">{{ t("myOrgs.create") }}</Button>
          </template>
        </EmptyState>
      </template>
      <Table :label="t('myOrgs.title')">
        <TableHeader>
          <TableRow>
            <TableHead>{{ t("myOrgs.organisation") }}</TableHead>
            <TableHead>{{ t("org.members.role") }}</TableHead>
            <TableHead class="text-right">{{ t("org.tabs.namespaces") }}</TableHead>
            <TableHead class="text-right">{{ t("org.tabs.packages") }}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          <TableRow v-for="o in data" :key="o.slug">
            <TableCell class="font-mono text-sm">
              <RouterLink
                :to="`/orgs/${encodeURIComponent(o.slug)}`"
                class="hover:underline underline-offset-[3px]"
                >{{ o.slug }}</RouterLink
              >
            </TableCell>
            <TableCell class="text-sm">{{ o.role ? t(orgRoleLabel(o.role)) : "—" }}</TableCell>
            <TableCell class="text-right font-mono text-sm tabular-nums">{{
              o.namespaces.length
            }}</TableCell>
            <TableCell class="text-right font-mono text-sm tabular-nums">{{
              o.package_count ?? "—"
            }}</TableCell>
          </TableRow>
        </TableBody>
      </Table>
    </AsyncState>

    <CreateOrgDialog v-model:open="createOpen" />
  </div>
</template>
