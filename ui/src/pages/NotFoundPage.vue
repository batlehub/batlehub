<script setup lang="ts">
import { useI18n } from "vue-i18n";
import { RouterLink } from "vue-router";
import { PageHeader } from "@/components/ui/page-header";
import { EmptyState } from "@/components/ui/empty-state";

const { t } = useI18n();
</script>

<template>
  <div class="space-y-6">
    <PageHeader :title="t('notFoundPage.title')" />
    <EmptyState :description="t('notFoundPage.description')">
      <template #action>
        <RouterLink to="/packages" class="text-primary underline underline-offset-[3px]">{{
          t("notFoundPage.toCatalog")
        }}</RouterLink>
      </template>
    </EmptyState>
  </div>
</template>
