<script setup lang="ts">
import { computed, ref } from 'vue'
import type { SecondaryDrawMode } from '@/composables/usePartieFlow'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'

const props = defineProps<{
  initialMode?: SecondaryDrawMode
  loading?: boolean
}>()

const emit = defineEmits<{
  back: []
  next: [mode: SecondaryDrawMode]
}>()

const mode = ref<SecondaryDrawMode>(props.initialMode ?? 'draw')

const hint = computed(() =>
  mode.value === 'manual'
    ? 'Vous indiquerez le secondaire déjà tiré pour chaque joueur.'
    : 'L’application tire au sort 3 secondaires pour chaque joueur. Chacun en choisit 1.',
)

function buttonClass(value: SecondaryDrawMode) {
  return mode.value === value
    ? 'border-primary bg-primary! text-primary-foreground hover:bg-primary/90'
    : 'border-border bg-black text-white hover:text-primary'
}
</script>

<template>
  <div class="grid gap-6">
    <p class="page-description">
      Choisissez comment les objectifs secondaires ont été obtenus.
    </p>

    <div class="grid gap-2">
      <Label>Objectifs secondaires</Label>
      <div class="flex flex-wrap items-center gap-3">
        <div
          class="flex items-center gap-0"
          role="group"
          aria-label="Tirage des secondaires"
        >
          <Button
            type="button"
            size="xs"
            variant="outline"
            :class="['rounded-r-none', buttonClass('draw')]"
            :aria-pressed="mode === 'draw'"
            @click="mode = 'draw'"
          >
            Tirer au sort
          </Button>
          <Button
            type="button"
            size="xs"
            variant="outline"
            :class="['rounded-l-none border-l-0', buttonClass('manual')]"
            :aria-pressed="mode === 'manual'"
            @click="mode = 'manual'"
          >
            Secondaires déjà tirés
          </Button>
        </div>
        <p class="text-sm text-muted-foreground">
          {{ hint }}
        </p>
      </div>
    </div>

    <div class="flex flex-col gap-2 sm:flex-row sm:justify-between">
      <Button type="button" variant="outline" @click="emit('back')">
        Précédent
      </Button>
      <Button type="button" :disabled="loading" @click="emit('next', mode)">
        Continuer
      </Button>
    </div>
  </div>
</template>
