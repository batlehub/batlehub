<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { listOrgPackages, setPackageVisibility } from "@/client/sdk.gen";
import type {
  OrgDto,
  OrgPackageDto,
  OrgPackageListResponse,
  RegistryInfo,
  Visibility,
} from "@/client/types.gen";
import { extractMessage, useApi } from "@/composables/useApi";
import { useAuth } from "@/composables/useAuth";
import { packagePath } from "@/config/navigation";
import { VISIBILITY_OPTIONS, visibilityShortLabel } from "@/config/visibility";
import { formatRelative } from "@/lib/format";
import { AsyncState } from "@/components/ui/async-state";
import { Button } from "@/components/ui/button";
import { EmptyState } from "@/components/ui/empty-state";
import { Label } from "@/components/ui/label";
import { Pagination } from "@/components/ui/pagination";
import { Select } from "@/components/ui/select";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import NamespaceUpload from "@/components/namespace/NamespaceUpload.vue";

const PER_PAGE = 50;

const props = defineProps<{
  org: OrgDto;
  registries: RegistryInfo[];
  canUpload: boolean;
  canManage: boolean;
}>();
const emit = defineEmits<{ attach: [] }>();

const { t } = useI18n();
const { token } = useAuth();

const registry = ref("");
const page = ref(0);
watch(registry, () => (page.value = 0));

const registryOptions = computed(() => [
  { value: "", label: t("org.packages.all") },
  ...[...new Set(props.org.namespaces.map((n) => n.registry))].map((r) => ({ value: r, label: r })),
]);

const { data, loading, error, reload } = useApi<OrgPackageListResponse>(
  () =>
    listOrgPackages({
      path: { slug: props.org.slug },
      query: { registry: registry.value || undefined, page: page.value, per_page: PER_PAGE },
    }) as Promise<{ data?: unknown; error?: unknown }>,
  [token, registry, page, computed(() => props.org.slug)],
);

const totalPages = computed(() => Math.ceil((data.value?.total ?? 0) / PER_PAGE));

const showUpload = ref(false);
const orgRegistries = computed(() =>
  props.registries.filter((r) => props.org.namespaces.some((n) => n.registry === r.name)),
);

// An owner sets each package's visibility here, as the namespace page used to.
const visibilityOptions = computed(() =>
  VISIBILITY_OPTIONS.map((o) => ({ value: o.value, label: t(o.shortLabel) })),
);
const saveError = ref<{ key: string; message: string } | null>(null);
const rowKey = (p: OrgPackageDto) => `${p.registry}/${p.name}`;

async function saveVisibility(p: OrgPackageDto, visibility: Visibility) {
  saveError.value = null;
  try {
    const { error: apiErr } = await setPackageVisibility({
      path: { registry: p.registry, name: p.name },
      body: { visibility },
    });
    if (apiErr) throw new Error((apiErr as { message?: string })?.message ?? t("common.apiError"));
    p.visibility = visibility;
  } catch (e) {
    saveError.value = { key: rowKey(p), message: extractMessage(e) };
  }
}
</script>

<template>
  <div class="space-y-4">
    <!-- §4.5 *Empty organisation*: the empty state carries the next action,
         which only an owner may take. -->
    <EmptyState
      v-if="!org.namespaces.length"
      :title="t('org.empty.title')"
      :description="t('org.empty.body')"
    >
      <template v-if="canManage" #action>
        <Button size="sm" @click="emit('attach')">{{ t("org.empty.attach") }}</Button>
      </template>
    </EmptyState>

    <template v-else>
      <div class="flex flex-wrap items-end justify-between gap-4">
        <div class="space-y-2 w-56">
          <Label for="org-packages-registry">{{ t("common.registry") }}</Label>
          <Select id="org-packages-registry" v-model="registry" :options="registryOptions" />
        </div>
        <Button
          v-if="canUpload"
          size="sm"
          variant="outline"
          :aria-expanded="showUpload"
          aria-controls="org-upload"
          @click="showUpload = !showUpload"
        >
          {{ t("org.packages.upload") }}
        </Button>
      </div>

      <div v-if="canUpload && showUpload" id="org-upload" class="border border-rule-soft p-4">
        <NamespaceUpload :registries="orgRegistries" />
      </div>

      <AsyncState
        :loading="loading && !data"
        :error="error"
        :empty="!data?.items.length"
        :empty-message="t('org.packages.empty')"
        :on-retry="reload"
      >
        <Table :label="t('org.tabs.packages')">
          <TableHeader>
            <TableRow>
              <TableHead>{{ t("org.packages.package") }}</TableHead>
              <TableHead>{{ t("common.registry") }}</TableHead>
              <TableHead>{{ t("org.packages.latest") }}</TableHead>
              <TableHead>{{ t("common.visibility") }}</TableHead>
              <TableHead>{{ t("org.packages.updated") }}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            <TableRow v-for="p in data?.items" :key="rowKey(p)">
              <TableCell class="font-mono text-sm">
                <RouterLink
                  :to="packagePath(p.registry, p.name)"
                  class="hover:underline underline-offset-[3px]"
                  >{{ p.name }}</RouterLink
                >
              </TableCell>
              <TableCell class="font-mono text-xs">{{ p.registry }}</TableCell>
              <TableCell class="font-mono text-xs">{{ p.latest }}</TableCell>
              <TableCell class="text-sm">
                <template v-if="canManage">
                  <Select
                    :model-value="p.visibility"
                    :options="visibilityOptions"
                    :aria-label="`${t('packageVisibility.packageVisibility')}: ${p.name}`"
                    class="w-36 text-xs"
                    @update:model-value="saveVisibility(p, $event as Visibility)"
                  />
                  <p
                    v-if="saveError?.key === rowKey(p)"
                    role="alert"
                    class="text-xs text-destructive mt-1"
                  >
                    {{ saveError.message }}
                  </p>
                </template>
                <template v-else>{{ t(visibilityShortLabel(p.visibility)) }}</template>
              </TableCell>
              <TableCell class="text-sm text-muted-foreground">{{
                formatRelative(p.updated)
              }}</TableCell>
            </TableRow>
          </TableBody>
        </Table>
        <Pagination
          v-if="totalPages > 1"
          :page="page"
          :total-pages="totalPages"
          @update:page="page = $event"
        />
      </AsyncState>
    </template>
  </div>
</template>
