<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { useRoute, useRouter } from "vue-router";
import { getOrg, listRegistries } from "@/client/sdk.gen";
import type { OrgDto, RegistryInfo } from "@/client/types.gen";
import { extractMessage, useApi } from "@/composables/useApi";
import { useAuth } from "@/composables/useAuth";
import { Button } from "@/components/ui/button";
import { EmptyState } from "@/components/ui/empty-state";
import { PageHeader } from "@/components/ui/page-header";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import OrgAttachDialog from "@/components/org/OrgAttachDialog.vue";
import OrgMembersTab from "@/components/org/OrgMembersTab.vue";
import OrgNamespacesTab from "@/components/org/OrgNamespacesTab.vue";
import OrgPackagesTab from "@/components/org/OrgPackagesTab.vue";
import OrgSettingsTab from "@/components/org/OrgSettingsTab.vue";

const { t } = useI18n();
const route = useRoute();
const router = useRouter();
const { token, identity, isAdmin } = useAuth();

const slug = computed(() => String(route.params.slug ?? ""));

const org = ref<OrgDto | null>(null);
const loading = ref(true);
const error = ref<string | null>(null);
/** §4.2: an unknown and a hidden organisation are the same 404, and the same page. */
const notFound = ref(false);

/** Which call owns the state, as in `useApi`: an answer for a slug already left is dropped. */
let seq = 0;

async function load() {
  const mine = ++seq;
  const current = () => mine === seq;
  error.value = null;
  try {
    const { data, error: apiErr, response } = await getOrg({ path: { slug: slug.value } });
    if (!current()) return;
    notFound.value = response?.status === 404;
    if (notFound.value) org.value = null;
    else if (apiErr) error.value = extractMessage(apiErr);
    else org.value = data as OrgDto;
  } catch (e) {
    if (!current()) return;
    error.value = extractMessage(e);
  } finally {
    if (current()) loading.value = false;
  }
}
watch(
  slug,
  () => {
    loading.value = true;
    org.value = null;
    void load();
  },
  { immediate: true },
);
/**
 * The caller, not the token: a silent OIDC refresh (every few minutes) swaps
 * the token for the same person, and reloading on it replaced `org`, which
 * resets the Settings form under someone typing. A different caller, or the
 * same one with other groups, reloads in place.
 */
const caller = computed(() => {
  const id = identity.value;
  return id
    ? [id.user_id ?? "", id.role, [...id.groups].sort((a, b) => a.localeCompare(b)).join(",")].join(
        "::",
      )
    : "";
});
watch(caller, () => void load());

const { data: registries } = useApi<RegistryInfo[]>(
  () => listRegistries() as Promise<{ data?: unknown; error?: unknown }>,
  [token],
);

// Presentation only (§4.4): the server refuses whatever these hide.
const role = computed(() => org.value?.role ?? null);
const isMember = computed(() => role.value !== null || isAdmin.value);
const canManage = computed(() => role.value === "owner" || isAdmin.value);
const canUpload = computed(() => canManage.value || role.value === "maintainer");

const memberCount = computed(() => {
  const c = org.value?.member_counts;
  return c ? c.owners + c.maintainers + c.members : undefined;
});

const TABS = ["packages", "members", "namespaces", "settings"] as const;
type Tab = (typeof TABS)[number];
const allowed = (tab: Tab) =>
  (tab !== "members" || isMember.value) && (tab !== "settings" || canManage.value);

/** `?tab=`, like the package page; an unknown or withheld tab is Packages. */
const activeTab = computed<Tab>({
  get() {
    const asked = route.query.tab as Tab | undefined;
    return asked && TABS.includes(asked) && allowed(asked) ? asked : "packages";
  },
  set(tab) {
    void router.replace({ path: route.path, query: { ...route.query, tab } });
  },
});

const attachOpen = ref(false);
function attached() {
  activeTab.value = "namespaces";
  void load();
}
</script>

<template>
  <div class="space-y-6">
    <EmptyState
      v-if="loading"
      class="mx-auto max-w-[64ch]"
      role="status"
      aria-live="polite"
      :title="t('org.loading')"
    />

    <EmptyState
      v-else-if="notFound"
      class="mx-auto max-w-[64ch]"
      role="status"
      :title="t('org.notFound.title')"
      :description="t('org.notFound.body')"
      data-testid="org-not-found"
    />

    <EmptyState
      v-else-if="error"
      class="mx-auto max-w-[64ch]"
      variant="error"
      role="alert"
      :title="t('org.couldNotLoad', { slug })"
      :description="error"
    >
      <template #action>
        <Button variant="outline" size="sm" @click="load()">{{ t("common.retry") }}</Button>
      </template>
    </EmptyState>

    <template v-else-if="org">
      <PageHeader :title="org.name" :description="org.description">
        <template #actions>
          <span class="font-mono text-sm text-muted-foreground">{{ org.slug }}</span>
        </template>
      </PageHeader>

      <Tabs v-model="activeTab">
        <TabsList :aria-label="t('org.tabs.label')" class="flex-wrap h-auto">
          <TabsTrigger value="packages">
            {{ t("org.tabs.packages") }}
            <span v-if="org.package_count != null" class="ml-1 tabular-nums">{{
              org.package_count
            }}</span>
          </TabsTrigger>
          <TabsTrigger v-if="isMember" value="members">
            {{ t("org.tabs.members") }}
            <span v-if="memberCount !== undefined" class="ml-1 tabular-nums">{{
              memberCount
            }}</span>
          </TabsTrigger>
          <TabsTrigger value="namespaces">
            {{ t("org.tabs.namespaces") }}
            <span class="ml-1 tabular-nums">{{ org.namespaces.length }}</span>
          </TabsTrigger>
          <TabsTrigger v-if="canManage" value="settings">{{ t("org.tabs.settings") }}</TabsTrigger>
        </TabsList>

        <TabsContent value="packages" class="pt-4">
          <OrgPackagesTab
            :org="org"
            :registries="registries ?? []"
            :can-upload="canUpload"
            :can-manage="canManage"
            @attach="attachOpen = true"
          />
        </TabsContent>
        <TabsContent v-if="isMember" value="members" class="pt-4">
          <OrgMembersTab :slug="org.slug" :can-manage="canManage" @changed="load()" />
        </TabsContent>
        <TabsContent value="namespaces" class="pt-4">
          <OrgNamespacesTab
            :org="org"
            :registries="registries ?? []"
            :can-manage="canManage"
            @attach="attachOpen = true"
            @changed="load()"
          />
        </TabsContent>
        <TabsContent v-if="canManage" value="settings" class="pt-4">
          <OrgSettingsTab :org="org" @changed="load()" />
        </TabsContent>
      </Tabs>

      <OrgAttachDialog
        v-if="canManage"
        v-model:open="attachOpen"
        :slug="org.slug"
        :registries="registries ?? []"
        @attached="attached"
      />
    </template>
  </div>
</template>
