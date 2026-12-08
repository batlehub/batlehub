<script setup lang="ts">
import { Resolution } from "@/components/ui/resolution";
import { useI18n } from "vue-i18n";
import { ref, computed, watch, onBeforeUnmount } from "vue";
import { RouterLink } from "vue-router";
import BulkActionBar from "@/components/admin/BulkActionBar.vue";
import PackageFilterBar from "@/components/admin/PackageFilterBar.vue";
import { useRowSelection } from "@/composables/useRowSelection";
import { PageHeader } from "@/components/ui/page-header";
import {
  listPackages,
  listRegistries,
  blockPackage,
  unblockPackage,
  bulkBlockPackages,
  bulkUnblockPackages,
  deletePackage,
  bulkDeletePackages,
} from "@/client/sdk.gen";
import type { RegistryInfo, ScanStatusDto } from "@/client/types.gen";
import ScanBadge from "@/components/package/ScanBadge.vue";
import { useApi, extractMessage } from "@/composables/useApi";
import { DestructiveConfirm } from "@/components/ui/destructive-confirm";
import { useAuth } from "@/composables/useAuth";
import { formatCount, formatDate as fmtDate } from "@/lib/format";
import { AsyncState } from "@/components/ui/async-state";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { EmptyState } from "@/components/ui/empty-state";
import { Card, CardHeader, CardContent } from "@/components/ui/card";
import { Announcer } from "@/components/ui/announcer";
import { Pagination } from "@/components/ui/pagination";
import {
  Table,
  TableHeader,
  TableBody,
  TableRow,
  TableHead,
  TableCell,
} from "@/components/ui/table";

const { t } = useI18n();

interface AdminPackageSummary {
  id: string;
  package_id: {
    registry: string;
    name: string;
    version: string;
    artifact?: string | null;
  };
  status:
    | { status: "available" }
    | {
        status: "blocked";
        reason: string;
        blocked_by: string;
        blocked_at: string;
      };
  last_accessed: string | null;
  last_accessed_by: string | null;
  access_count: number;
  /** The server stopped counting at `access_count`. */
  access_count_capped?: boolean;
  /** RFC 0044: absent without `[security]` or without quarantine:read. */
  scan_status?: ScanStatusDto | null;
}

const { token } = useAuth();

interface AdminPackageListResponse {
  items: AdminPackageSummary[];
  total: number;
  page: number;
  per_page: number;
  scan_status_unavailable?: boolean;
}

/**
 * Every filter, and the page, go to the server: it caps `per_page` at 100, so a
 * browser-side filter over one page searched only the first hundred rows.
 */
const registryFilter = ref("");
const blockedOnly = ref(false);
const search = ref("");
/** The box stays live; the request is built from this, 300 ms later (as AuditLog). */
const nameQuery = ref("");
const page = ref(0);
const PER_PAGE = 100;

let searchTimer: ReturnType<typeof setTimeout> | null = null;
watch(search, () => {
  if (searchTimer) clearTimeout(searchTimer);
  searchTimer = setTimeout(() => {
    searchTimer = null;
    nameQuery.value = search.value.trim();
  }, 300);
});
onBeforeUnmount(() => {
  if (searchTimer) clearTimeout(searchTimer);
});
watch([registryFilter, blockedOnly, nameQuery], () => {
  page.value = 0;
});

const {
  data: packagesResponse,
  error,
  loading,
  reload,
} = useApi<AdminPackageListResponse>(
  () =>
    listPackages({
      query: {
        page: page.value,
        per_page: PER_PAGE,
        ...(nameQuery.value ? { name: nameQuery.value } : {}),
        ...(registryFilter.value ? { registry: registryFilter.value } : {}),
        ...(blockedOnly.value ? { blocked_only: true } : {}),
      },
    }) as Promise<{
      data?: unknown;
      error?: unknown;
    }>,
  [token, registryFilter, blockedOnly, nameQuery, page],
);

const packages = computed(() => packagesResponse.value?.items ?? null);
const rows = computed(() => packages.value ?? []);
const totalPages = computed(() =>
  packagesResponse.value
    ? Math.max(1, Math.ceil(packagesResponse.value.total / packagesResponse.value.per_page))
    : 1,
);

const actionError = ref<string | null>(null);

const { data: registries } = useApi<RegistryInfo[]>(
  () => listRegistries() as Promise<{ data?: unknown; error?: unknown }>,
  [token],
);

// ── Block existing package ────────────────────────────────────────────────────

async function block(pkg: AdminPackageSummary) {
  const reason = blockReason.value.trim();
  // Said, not swallowed. `runPending` clears `pending` — closing the dialog —
  // before dispatching here, so a bare `return` left the operator looking at a
  // dismissed dialog, an unblocked package and no message at all.
  if (!reason) {
    actionError.value = t("adminPackages.blockNeedsReason");
    return;
  }
  actionError.value = null;
  try {
    // `res.error`, not `catch` alone. The generated client is built without
    // `throwOnError`, so an HTTP failure *resolves* rather than throws: a 403
    // or 409 fell straight through to `reload()` and the operator saw the
    // dialog close on a package that is still Available, with no message
    // anywhere — indistinguishable from a block the server accepted and
    // ignored. Same guard `AdminBulk` already applies.
    const res = await blockPackage({
      body: {
        registry: pkg.package_id.registry,
        name: pkg.package_id.name,
        version: pkg.package_id.version,
        artifact: pkg.package_id.artifact,
        reason,
      },
    });
    if (res.error) {
      actionError.value = extractMessage(res.error);
      return;
    }
    reload();
  } catch (e: unknown) {
    actionError.value = extractMessage(e);
  }
}

async function unblock(pkg: AdminPackageSummary) {
  actionError.value = null;
  try {
    // See `block()` above: the client resolves on HTTP failure, so the error
    // has to be read off the response rather than waited for as an exception.
    const res = await unblockPackage({
      body: {
        registry: pkg.package_id.registry,
        name: pkg.package_id.name,
        version: pkg.package_id.version,
        artifact: pkg.package_id.artifact,
      },
    });
    if (res.error) {
      actionError.value = extractMessage(res.error);
      return;
    }
    reload();
  } catch (e: unknown) {
    actionError.value = extractMessage(e);
  }
}

async function deletePkg(pkg: AdminPackageSummary) {
  actionError.value = null;
  try {
    const { error, response } = await deletePackage({
      body: {
        registry: pkg.package_id.registry,
        name: pkg.package_id.name,
        version: pkg.package_id.version,
        artifact: pkg.package_id.artifact ?? null,
      },
    });
    // no response: the request itself failed, as a rejected fetch did
    if (!response) throw error;
    if (!response.ok) {
      // `ErrorBody` puts the kind in `error` ("Forbidden") and the reason in
      // `message`; the reason is the part the operator can act on.
      const body = error as { error?: string; message?: string };
      throw new Error(body.message ?? body.error ?? `HTTP ${response.status}`);
    }
    reload();
  } catch (e: unknown) {
    actionError.value = extractMessage(e);
  }
}

// ── Multi-select + bulk actions ───────────────────────────────────────────────

const bulkLoading = ref(false);
const bulkResultMsg = ref<string | null>(null);

/**
 * One sentence for all three bulk verbs.
 *
 * These were three template literals with a hand-built `, N failed` suffix,
 * which is a sentence assembled from fragments — the shape that cannot be
 * translated, because the clause order is a property of the language and not of
 * the code. The catalogue owns the whole sentence and pluralises the noun; the
 * verb is a key so French can inflect it.
 */
const BULK_KEYS = {
  blocked: "adminPackages.bulkBlocked",
  unblocked: "adminPackages.bulkUnblocked",
  deleted: "adminPackages.bulkDeleted",
} as const;

function bulkOutcome(verb: keyof typeof BULK_KEYS, ok: number, failed: number): string {
  const done = t(BULK_KEYS[verb], { count: ok }, ok);
  return failed ? t("adminPackages.bulkWithFailures", { done, failed }, failed) : done;
}

function pkgKey(pkg: AdminPackageSummary) {
  return `${pkg.package_id.registry}:${pkg.package_id.name}:${pkg.package_id.version}:${pkg.package_id.artifact ?? ""}`;
}

const {
  selected,
  allSelected,
  toggleAll,
  toggle: toggleOne,
  clear: clearSelection,
} = useRowSelection(rows, pkgKey);

/** Every row seen, so a selection made on another page or filter still resolves to its package. */
const seen = new Map<string, AdminPackageSummary>();
watch(packages, (rows) => rows?.forEach((p) => seen.set(pkgKey(p), p)), { immediate: true });
const selectedPackages = computed(() => [...selected.value].flatMap((k) => seen.get(k) ?? []));

async function bulkBlock() {
  const reason = blockReason.value.trim();
  if (!reason) {
    actionError.value = t("adminPackages.blockNeedsReason");
    return;
  }
  bulkLoading.value = true;
  bulkResultMsg.value = null;
  try {
    const res = await bulkBlockPackages({
      body: {
        items: selectedPackages.value.map((p) => ({
          registry: p.package_id.registry,
          name: p.package_id.name,
          version: p.package_id.version,
          artifact: p.package_id.artifact ?? null,
          reason,
        })),
      },
    });
    if (res.error) {
      // Without this the request failed, the selection cleared, the table
      // reloaded, and the page said nothing at all — a failed bulk action
      // looked exactly like a successful one.
      actionError.value = extractMessage(res.error);
      return;
    }
    const r = res.data;
    if (r) {
      bulkResultMsg.value = bulkOutcome("blocked", r.succeeded_count, r.failed_count);
    }
  } catch (e) {
    actionError.value = extractMessage(e);
  } finally {
    bulkLoading.value = false;
    clearSelection();
    reload();
  }
}

async function bulkUnblock() {
  bulkLoading.value = true;
  bulkResultMsg.value = null;
  try {
    const res = await bulkUnblockPackages({
      body: {
        items: selectedPackages.value.map((p) => ({
          registry: p.package_id.registry,
          name: p.package_id.name,
          version: p.package_id.version,
          artifact: p.package_id.artifact ?? null,
        })),
      },
    });
    if (res.error) {
      // Without this the request failed, the selection cleared, the table
      // reloaded, and the page said nothing at all — a failed bulk action
      // looked exactly like a successful one.
      actionError.value = extractMessage(res.error);
      return;
    }
    const r = res.data;
    if (r) {
      bulkResultMsg.value = bulkOutcome("unblocked", r.succeeded_count, r.failed_count);
    }
  } catch (e) {
    actionError.value = extractMessage(e);
  } finally {
    bulkLoading.value = false;
    clearSelection();
    reload();
  }
}

async function bulkDelete() {
  bulkLoading.value = true;
  bulkResultMsg.value = null;
  try {
    const { data, error, response } = await bulkDeletePackages({
      body: {
        items: selectedPackages.value.map((p) => ({
          registry: p.package_id.registry,
          name: p.package_id.name,
          version: p.package_id.version,
          artifact: p.package_id.artifact ?? null,
        })),
      },
    });
    // no response: the request itself failed, as a rejected fetch did
    if (!response) throw error;
    if (!response.ok) {
      // The same defect the comment in `bulkBlock` describes: with no status
      // check a 500 with an empty body parsed to `{}` and announced "Deleted 0
      // packages." — a failed bulk delete reported as a success.
      const json = error as { message?: string; error?: string };
      actionError.value = json.message ?? json.error ?? `HTTP ${response.status}`;
      return;
    }
    bulkResultMsg.value = bulkOutcome(
      "deleted",
      data?.succeeded_count ?? 0,
      data?.failed_count ?? 0,
    );
  } catch (e) {
    // An error, not a result: written to `bulkResultMsg` it read as an outcome.
    actionError.value = extractMessage(e);
  } finally {
    bulkLoading.value = false;
    clearSelection();
    reload();
  }
}

// ── Pre-block form ────────────────────────────────────────────────────────────

/**
 * The "Block a package" form is gone (RFC 0004 Phase 5, *distill*).
 *
 * It asked an operator to type a registry, name, version and artifact by hand
 * — while a list of packages sat on the same screen — and it was a one-row
 * copy of `/admin/packages/bulk`, one tab away, which does the same job with
 * validation, a preview table and a per-item failure report this page threw
 * away. Blocking something that is *not here yet* is that page's question; the
 * toolbar links to it rather than answering it twice.
 */

type PendingAction =
  | { kind: "delete-one"; pkg: AdminPackageSummary }
  | { kind: "block-one"; pkg: AdminPackageSummary }
  | { kind: "bulk-block" }
  | { kind: "bulk-delete" }
  | { kind: "bulk-unblock" };

/** The reason a block carries, collected by the dialog rather than a prompt. */
const blockReason = ref("");

const pending = ref<PendingAction | null>(null);

const confirmProps = computed(() => {
  const action = pending.value;
  if (!action) return null;
  if (action.kind === "delete-one") {
    const id = action.pkg.package_id;
    return {
      action: t("common.delete"),
      count: 1,
      itemNoun: t("adminPackages.itemPackageRecord"),
      scope: t("adminPackages.scopeDeleteOne", {
        name: id.name,
        version: id.version,
        registry: id.registry,
      }),
      reversible: false,
      // Stated here rather than inherited. This is the one action the stock
      // sentence was ever true of, and leaving it implicit is what let three
      // other irreversible verbs borrow a consequence that does not happen.
      consequence: t("adminPackages.deleteConsequence"),
      confirmName: id.name,
    };
  }
  if (action.kind === "block-one") {
    const id = action.pkg.package_id;
    return {
      action: t("common.block"),
      count: 1,
      itemNoun: t("adminPackages.itemPackage"),
      scope: t("adminPackages.scopeBlockOne", {
        name: id.name,
        version: id.version,
        registry: id.registry,
      }),
      reversible: true,
    };
  }
  if (action.kind === "bulk-block") {
    return {
      action: t("common.block"),
      count: selected.value.size,
      itemNoun: t("adminPackages.itemPackage"),
      scope: t("adminPackages.scopeBlockSelection"),
      reversible: true,
    };
  }
  if (action.kind === "bulk-delete") {
    return {
      action: t("common.delete"),
      count: selected.value.size,
      itemNoun: t("adminPackages.itemPackageRecord"),
      scope: t("adminPackages.scopeDeleteSelection"),
      reversible: false,
      consequence: t("adminPackages.deleteConsequence"),
      // A keyword, not an identifier: unlike `delete-one` above — where the
      // typed name is the package's own and `Foo` is a different package from
      // `foo` — there is nothing here for the case to disambiguate.
      confirmName: "delete",
      confirmCaseInsensitive: true,
    };
  }
  return {
    action: t("common.unblock"),
    count: selected.value.size,
    itemNoun: t("adminPackages.itemPackage"),
    scope: t("adminPackages.scopeSelection"),
    reversible: true,
  };
});

async function runPending(): Promise<void> {
  const action = pending.value;
  pending.value = null;
  if (!action) return;
  if (action.kind === "delete-one") await deletePkg(action.pkg);
  else if (action.kind === "block-one") await block(action.pkg);
  else if (action.kind === "bulk-block") await bulkBlock();
  else if (action.kind === "bulk-delete") await bulkDelete();
  else await bulkUnblock();
}
</script>

<template>
  <div class="space-y-6">
    <!-- An outcome announced, not only rendered (RFC 0004-bis §2.6). Every bulk
         result, block, warm and cache invalidation in this console reached
         sighted users only — on the surface whose audience includes the one
         person able to perform destructive actions. -->
    <Announcer :message="bulkResultMsg ?? ''" />
    <PageHeader
      :title="t('adminNav.allPackages')"
      :count="packagesResponse?.total"
      :description="t('adminPackages.pageDescription')"
    />
    <!-- The form that used to sit here is `/admin/packages/bulk`, one tab
         away and better at the job. A link, not a second implementation. -->
    <p class="text-sm text-muted-foreground">
      <i18n-t keypath="adminPackages.blockNotHereYet" tag="span">
        <template #link>
          <!-- Underlined at rest, not on hover. Crimson on this sentence's dim
               ink measures 1.28:1 against the surrounding text, so colour alone
               cannot mark it as a link: axe's `link-in-text-block` wants 3:1 or
               a non-colour cue. The same fix the catalog's denial notes already
               carry — and the reason it went unnoticed here is that the gate
               measures 1440 and 390, where this sentence does not wrap into a
               text block; it fails at 820–1023, which nothing measured. -->
          <RouterLink
            to="/admin/packages/bulk"
            class="text-primary underline underline-offset-[3px]"
            >{{ t("adminNav.bulkBlock") }}</RouterLink
          >
        </template>
      </i18n-t>
    </p>

    <!-- Bulk action bar.

         Block and Delete were the same crimson fill side by side — one undoes
         with a click, the other erases artifacts for good. Block is now the
         outlined control (its confirmation carries the weight), and Delete is
         the bar's one filled action, set apart at the far end so it is never
         the button beside the one you meant. -->
    <BulkActionBar
      v-if="selected.size > 0"
      :label="t('adminPackages.selectedCount', { count: selected.size }, selected.size)"
      @clear="clearSelection"
    >
      <Button
        size="sm"
        variant="outline"
        :disabled="bulkLoading"
        @click="
          blockReason = '';
          pending = { kind: 'bulk-block' };
        "
        >{{ t("adminPackages.blockSelected") }}</Button
      >
      <Button
        size="sm"
        variant="outline"
        :disabled="bulkLoading"
        @click="pending = { kind: 'bulk-unblock' }"
        >{{ t("adminPackages.unblockSelected") }}</Button
      >
      <template #end>
        <Button
          size="sm"
          variant="destructive"
          class="ml-auto"
          :disabled="bulkLoading"
          @click="pending = { kind: 'bulk-delete' }"
          >{{ t("adminPackages.deleteSelected") }}</Button
        >
      </template>
    </BulkActionBar>

    <!-- Outside the selection-gated bar above: every bulk handler clears the
         selection in its `finally`, so a message rendered inside that bar was
         written into a node destroyed in the same tick and never seen. -->
    <!-- A plain paragraph: the Announcer at the top already speaks it. -->
    <p v-if="bulkResultMsg" class="text-sm text-muted-foreground">
      {{ bulkResultMsg }}
    </p>

    <!-- Package list -->
    <Card>
      <CardHeader class="space-y-3 pb-3">
        <div class="flex flex-row items-center justify-end space-y-0">
          <Button variant="outline" size="sm" @click="reload"> {{ t("common.refresh") }} </Button>
        </div>
        <PackageFilterBar
          v-model:search="search"
          v-model:registry-filter="registryFilter"
          v-model:blocked-only="blockedOnly"
          :registries="registries"
        />
      </CardHeader>
      <CardContent class="p-0">
        <p v-if="actionError" class="px-6 pt-4 text-sm text-destructive">
          {{ actionError }}
        </p>
        <AsyncState :loading="loading && !packagesResponse" :error="error" :empty="!rows.length">
          <!-- Every filter counts: a registry or "blocked only" that matched
               nothing is not an empty catalogue. -->
          <template #empty>
            <EmptyState
              v-if="search || registryFilter || blockedOnly"
              filtered
              :title="t('adminPackages.noPackagesMatchYourFilter')"
              :description="t('adminPackages.tryClearingTheFilter')"
            />
            <EmptyState v-else :title="t('adminPackages.noPackagesYet')" />
          </template>

          <Table :label="t('common.packages')">
            <TableHeader>
              <TableRow>
                <TableHead class="w-8">
                  <input
                    type="checkbox"
                    :aria-label="t('adminPackages.selectAllPackages')"
                    :checked="allSelected"
                    class="cursor-pointer"
                    @change="toggleAll"
                  />
                </TableHead>
                <!--
                  Six columns, not ten (RFC 0004-bis §6.1).

                  Measured at 1440: the table wanted ~1650px intrinsic in a
                  1134px container, so the row verbs sat off-screen at the
                  console's own standard width. The two links that were an
                  unlabelled nav column are now *on* the cells they are about —
                  the name opens the package, the version opens the artifact
                  query — which is where a reader already points; `artifact` is
                  folded into the name cell, and `last_accessed_by` moved to the
                  detail page, where one row's history belongs.
                -->
                <TableHead>{{ t("common.registry") }}</TableHead>
                <TableHead>{{ t("common.name") }}</TableHead>
                <TableHead>{{ t("common.version") }}</TableHead>
                <TableHead>{{ t("common.status") }}</TableHead>
                <TableHead>{{ t("adminPackages.lastPulled") }}</TableHead>
                <TableHead class="text-right"> {{ t("common.downloads") }} </TableHead>
                <TableHead class="text-right"> {{ t("common.actions") }} </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              <!-- No row tint. `bg-destructive/5` measured 1.03:1 in dark and
                   1.09:1 in light — DESIGN.md's Undependable Fill Rule in its
                   plainest form, a fill standing in for a state channel while
                   being, measurably, invisible. The state is carried by the
                   status cell below: the word ("Blocked"), the hue (the
                   `destructive` badge) and the reason under it. -->
              <!--
                Keyed by the package, not by its position.

                `:key="i"` made the *row element* the identity, so filtering
                re-labelled the existing rows in place instead of moving them.
                Nothing bound broke — every visible bit of a row is a bound
                value, and `:checked` is written on every patch — but keyboard
                focus is not a bound value. It sits on a DOM node, and the node
                stayed where it was: focus a checkbox, type in the filter, and
                the focus ring is now on a *different package*, silently. On a
                page whose row actions are block, unblock and delete.

                `pkgKey` was already here for the selection `Set`. It is the
                row's identity in every other respect; it is its identity here
                too.
              -->
              <TableRow v-for="pkg in rows" :key="pkgKey(pkg)">
                <TableCell class="w-8">
                  <input
                    type="checkbox"
                    :aria-label="t('adminPackages.selectPackage', { name: pkg.package_id.name })"
                    :checked="selected.has(pkgKey(pkg))"
                    class="cursor-pointer"
                    @change="toggleOne(pkg)"
                  />
                </TableCell>
                <TableCell class="font-mono text-xs">
                  {{ pkg.package_id.registry }}
                </TableCell>
                <TableCell class="font-medium">
                  <RouterLink
                    :to="`/packages/${encodeURIComponent(
                      pkg.package_id.registry,
                    )}/${encodeURIComponent(pkg.package_id.name)}`"
                    class="text-primary underline underline-offset-2"
                  >
                    {{ pkg.package_id.name }}
                  </RouterLink>
                  <span
                    v-if="pkg.package_id.artifact"
                    class="ml-2 font-mono text-xs text-muted-foreground"
                    >{{ pkg.package_id.artifact }}</span
                  >
                </TableCell>
                <TableCell class="font-mono text-xs">
                  <RouterLink
                    :to="{
                      path: `/packages/${encodeURIComponent(
                        pkg.package_id.registry,
                      )}/${encodeURIComponent(pkg.package_id.name)}`,
                      query: {
                        version: pkg.package_id.version,
                        ...(pkg.package_id.artifact ? { artifact: pkg.package_id.artifact } : {}),
                      },
                    }"
                    class="text-primary underline underline-offset-2"
                  >
                    {{ pkg.package_id.version }}
                  </RouterLink>
                </TableCell>
                <TableCell>
                  <div class="space-y-1">
                    <Resolution
                      v-if="pkg.status.status === 'blocked'"
                      state="blocked"
                      :label="t('common.blocked')"
                    />
                    <Badge v-else variant="secondary">{{
                      t("packageVersionsTable.available")
                    }}</Badge>
                    <p v-if="pkg.status.status === 'blocked'" class="text-xs text-muted-foreground">
                      {{ pkg.status.reason }}
                    </p>
                    <ScanBadge
                      :status="pkg.scan_status"
                      :unavailable="packagesResponse?.scan_status_unavailable === true"
                      in-list
                    />
                  </div>
                </TableCell>
                <TableCell class="text-xs tabular-nums whitespace-nowrap">
                  {{ fmtDate(pkg.last_accessed) }}
                </TableCell>
                <TableCell class="text-right tabular-nums">
                  {{ formatCount(pkg.access_count, { capped: pkg.access_count_capped }) }}
                </TableCell>
                <TableCell class="text-right">
                  <div class="flex gap-1 justify-end">
                    <Button
                      v-if="pkg.status.status === 'blocked'"
                      variant="outline"
                      size="sm"
                      @click="unblock(pkg)"
                    >
                      {{ t("common.unblock") }}
                    </Button>
                    <Button
                      v-else
                      variant="outline"
                      size="sm"
                      @click="
                        blockReason = '';
                        pending = { kind: 'block-one', pkg };
                      "
                    >
                      {{ t("common.block") }}
                    </Button>
                    <Button
                      variant="danger"
                      size="sm"
                      @click="pending = { kind: 'delete-one', pkg }"
                    >
                      {{ t("common.delete") }}
                    </Button>
                  </div>
                </TableCell>
              </TableRow>
            </TableBody>
          </Table>
          <Pagination
            v-if="packagesResponse && packagesResponse.total > packagesResponse.per_page"
            v-model:page="page"
            :total-pages="totalPages"
            class="px-6 py-3"
          />
        </AsyncState>
      </CardContent>
    </Card>
  </div>

  <DestructiveConfirm
    v-if="confirmProps"
    :open="pending !== null"
    v-bind="confirmProps"
    :loading="bulkLoading"
    :error="actionError"
    @update:open="(open: boolean) => !open && (pending = null)"
    @confirm="runPending"
  >
    <template v-if="pending?.kind === 'block-one' || pending?.kind === 'bulk-block'">
      <div class="space-y-1">
        <Label for="block-reason">{{ t("common.reason") }}</Label>
        <Input id="block-reason" v-model="blockReason" placeholder="CVE-2025-29927" />
      </div>
    </template>
  </DestructiveConfirm>
</template>
