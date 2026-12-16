<script setup lang="ts">
import { computed, onMounted, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { toast } from 'vue-sonner'
import { ArrowLeft, Eye, Play, Trash2 } from '@lucide/vue'
import {
  fetchArmies,
  fetchMatch,
  fetchPackSecondaries,
  fetchRanking,
  fetchScenarioPack,
  fetchTournament,
  deleteMatch,
  startMatch,
  updateMatchProgress,
} from '@/lib/api'
import { DEFAULT_SCENARIO_PACK_SLUG } from '@/types/elo'
import type {
  Army,
  MatchOutcome,
  MatchRecord,
  RankedPlayer,
  ScenarioSummary,
  SecondaryObjective,
  TournamentDetail,
  TournamentMatch,
} from '@/types/elo'
import PartieStepJoueurs from '@/components/partie/PartieStepJoueurs.vue'
import PartieStepLieutenant from '@/components/partie/PartieStepLieutenant.vue'
import PartieStepModeSecondaires from '@/components/partie/PartieStepModeSecondaires.vue'
import PartieStepResultat from '@/components/partie/PartieStepResultat.vue'
import PartieStepScenario from '@/components/partie/PartieStepScenario.vue'
import PartieStepSecondaires from '@/components/partie/PartieStepSecondaires.vue'
import PartieStepper from '@/components/partie/PartieStepper.vue'
import SecondaryCardGrid from '@/components/partie/SecondaryCardGrid.vue'
import ScenarioDetailView from '@/components/ScenarioDetailView.vue'
import ImageViewer, { type ImageViewerItem } from '@/components/ImageViewer.vue'
import { useAuth } from '@/composables/useAuth'
import { useAdminEditMode } from '@/composables/useAdminEditMode'
import { useAppSidePanel } from '@/composables/useAppSidePanel'
import { useNetworkStatus } from '@/composables/useNetworkStatus'
import {
  usePartieFlow,
  type PartieStep,
  type SecondaryDrawMode,
} from '@/composables/usePartieFlow'
import type { PartieLieutenant } from '@/lib/lieutenantRoll'
import { COMBAT_ESPRIT_SLUG } from '@/lib/combatEspritDraft'
import {
  COUPE_REQUIRES_NETWORK,
  flushOneLocalPartie,
  flushPartieOutbox,
  getLocalPartie,
  isClientUuid,
  loadPartieCatalog,
  newClientUuid,
  removeLocalPartie,
  removeLocalPartiesForServerId,
  savePartieCatalog,
  upsertLocalPartie,
  type LocalPartieDraft,
} from '@/lib/partieOffline'
import { waitConfirmationAck } from '@/composables/useServerConfirmAck'
import { secondaryImageSrc } from '@/lib/secondaryImages'
import { shufflePick } from '@/lib/shufflePick'
import { formatPartieMatchup } from '@/lib/tournamentMatchDisplay'
import { canResumePartie } from '@/lib/matchParticipant'
import { externalHref } from '@/lib/utils'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'

const route = useRoute()
const router = useRouter()
const { player: currentPlayer, isAuthenticated, login, initialized: authInitialized } = useAuth()
const { showAdminUi: isAdmin, isEditMode } = useAdminEditMode()
const { setCustomSide } = useAppSidePanel()
const { isOnline } = useNetworkStatus()

const {
  step,
  stepIndex,
  matchId,
  clientUuid,
  adversaire,
  countsForElo,
  player1,
  player2,
  scenario,
  secondaryDrawMode,
  secondariesPlayer1,
  secondariesPlayer2,
  secondaryPool,
  chosenSecondaryPlayer1,
  chosenSecondaryPlayer2,
  lieutenant,
  scores,
  resolvedOutcome,
  STEPS,
  activeSteps,
  setMatchId,
  setClientUuid,
  setAdversaire,
  setCountsForElo,
  setJoueurs,
  setSecondaryDrawMode,
  setScenario,
  setSecondaries,
  setLieutenant,
  goTo,
  prevStep,
  nextStep,
  reset,
} = usePartieFlow()

const players = ref<RankedPlayer[]>([])
const armies = ref<Army[]>([])
const scenarios = ref<ScenarioSummary[]>([])
const secondaries = ref<SecondaryObjective[]>([])
const loadingPlayers = ref(true)
const loadingArmies = ref(true)
const loadingScenarios = ref(true)
const loadingSecondaries = ref(true)
const saving = ref(false)
const deleting = ref(false)
const apiOnline = ref(true)
const tournamentDetail = ref<TournamentDetail | null>(null)
const tournamentMatch = ref<TournamentMatch | null>(null)
/** Listes choisies à l’étape lieutenant (mode tournoi). */
const tournamentListSlots = ref<{ player1: number; player2: number } | null>(null)

const tournamentMatchId = computed(() => {
  const raw = route.query.tournamentMatchId
  const id = Number(Array.isArray(raw) ? raw[0] : raw)
  return Number.isFinite(id) && id > 0 ? id : null
})

const isTournamentPartie = computed(
  () => Boolean(tournamentMatchId.value || tournamentMatch.value),
)

function currentDraft(overrides: Partial<LocalPartieDraft> = {}): LocalPartieDraft | null {
  if (!clientUuid.value || !player1.value || !player2.value) return null
  return {
    client_uuid: clientUuid.value,
    server_id: matchId.value && matchId.value > 0 ? matchId.value : null,
    player1: player1.value.name,
    player2: player2.value.name,
    adversaire: adversaire.value ?? undefined,
    player1_army_id: player1.value.armyId,
    player2_army_id: player2.value.armyId,
    counts_for_elo: countsForElo.value,
    secondary_draw_mode: secondaryDrawMode.value,
    player1_secondary_slugs: secondariesPlayer1.value,
    player2_secondary_slugs: secondariesPlayer2.value,
    secondary_pool_slugs: secondaryPool.value,
    player1_chosen_secondary: chosenSecondaryPlayer1.value,
    player2_chosen_secondary: chosenSecondaryPlayer2.value,
    scenario: scenario.value,
    lieutenant: lieutenant.value,
    scores: { ...scores.value },
    partie_step: step.value,
    updated_at: Date.now(),
    ...overrides,
  }
}

function persistDraft(overrides: Partial<LocalPartieDraft> = {}) {
  if (isTournamentPartie.value) return
  const draft = currentDraft(overrides)
  if (!draft) return
  upsertLocalPartie(draft)
}

function hydrateFromLocal(draft: LocalPartieDraft) {
  setClientUuid(draft.client_uuid)
  setMatchId(draft.server_id && draft.server_id > 0 ? draft.server_id : null)
  setJoueurs(
    draft.player1,
    draft.player1_army_id,
    draft.player2,
    draft.player2_army_id,
  )
  setAdversaire(draft.adversaire ?? null)
  setCountsForElo(draft.counts_for_elo)
  setSecondaryDrawMode(draft.secondary_draw_mode)
  if (draft.scenario) setScenario(draft.scenario)
  setSecondaries(
    draft.player1_secondary_slugs,
    draft.player2_secondary_slugs,
    draft.player1_chosen_secondary,
    draft.player2_chosen_secondary,
    draft.secondary_pool_slugs,
  )
  if (draft.lieutenant) setLieutenant(draft.lieutenant)
  scores.value = { ...draft.scores }
  const resumeStep = draft.complete ? 'resultat' : draft.partie_step
  if (STEPS.includes(resumeStep)) goTo(resumeStep)
}

async function syncLocalDraft(): Promise<MatchRecord | null> {
  const draft = currentDraft()
  if (!draft || !isOnline.value) return null
  const record = await flushOneLocalPartie(draft)
  if (record.id > 0) setMatchId(record.id)
  persistDraft({ server_id: record.id > 0 ? record.id : draft.server_id })
  return record
}

function registrationFor(name: string | null | undefined) {
  if (!name || !tournamentDetail.value) return undefined
  const key = name.toLowerCase()
  return tournamentDetail.value.registrations.find(
    (reg) => reg.player_name.toLowerCase() === key,
  )
}

const isFinalPhaseTournamentMatch = computed(() => {
  const match = tournamentMatch.value
  const detail = tournamentDetail.value
  if (!match) return false
  if (match.phase !== 'pool') return true
  if (!detail || detail.structure !== 'pools_final' || match.pool_id == null) return false
  const pool = detail.pools.find((candidate) => candidate.id === match.pool_id)
  return pool != null && pool.position > detail.pool_count
})

const tournamentListLabel = computed(() =>
  isFinalPhaseTournamentMatch.value ? 'Liste de phase finale' : 'Liste d’inscription',
)

const player1HasList2 = computed(() => {
  const reg = registrationFor(player1.value?.name)
  if (!reg) return false
  if (isFinalPhaseTournamentMatch.value) return Boolean(reg.has_bracket_list_2)
  return Boolean(reg.has_army_list_2)
})

const player2HasList2 = computed(() => {
  const reg = registrationFor(player2.value?.name)
  if (!reg) return false
  if (isFinalPhaseTournamentMatch.value) return Boolean(reg.has_bracket_list_2)
  return Boolean(reg.has_army_list_2)
})

const matchupLabel = computed(() => {
  if (!player1.value || !player2.value) return ''
  return formatPartieMatchup(player1.value, player2.value, armies.value, players.value)
})

function playerDisplayName(name: string): string {
  return players.value.find((player) => player.name === name)?.display_name ?? name
}

const player1DisplayName = computed(() =>
  player1.value ? playerDisplayName(player1.value.name) : '',
)

const player2DisplayName = computed(() =>
  player2.value ? playerDisplayName(player2.value.name) : '',
)

const missionMode = ref(false)
const missionImageViewerOpen = ref(false)
const missionImageViewerIndex = ref(0)
const missionImageViewerItems = ref<ImageViewerItem[]>([])

const isCombatEsprit = computed(() => scenario.value?.slug === COMBAT_ESPRIT_SLUG)

const myPlayerSlot = computed<1 | 2 | null>(() => {
  const me = currentPlayer.value?.name
  if (!me || !player1.value || !player2.value) return null
  if (player1.value.name === me) return 1
  if (player2.value.name === me) return 2
  return null
})

const secondariesReady = computed(() => {
  if (!scenario.value || myPlayerSlot.value == null) return false
  if (isCombatEsprit.value) {
    return (
      secondariesPlayer1.value.length === 3 &&
      secondariesPlayer2.value.length === 3 &&
      Boolean(chosenSecondaryPlayer1.value) &&
      Boolean(chosenSecondaryPlayer2.value)
    )
  }
  return Boolean(chosenSecondaryPlayer1.value && chosenSecondaryPlayer2.value)
})

const canShowMission = computed(
  () =>
    secondariesReady.value &&
    myPlayerSlot.value != null &&
    (step.value === 'lieutenant' ||
      step.value === 'resultat' ||
      step.value === 'choix'),
)

const myMissionSlugs = computed(() => {
  if (myPlayerSlot.value === 1) return secondariesPlayer1.value
  if (myPlayerSlot.value === 2) return secondariesPlayer2.value
  return []
})

const myMissionCards = computed(() =>
  myMissionSlugs.value
    .map((slug) => secondaries.value.find((item) => item.slug === slug))
    .filter((item): item is SecondaryObjective => item != null),
)

const myChosenSecondary = computed(() => {
  const slug =
    myPlayerSlot.value === 1
      ? chosenSecondaryPlayer1.value
      : myPlayerSlot.value === 2
        ? chosenSecondaryPlayer2.value
        : null
  if (!slug) return null
  return secondaries.value.find((item) => item.slug === slug) ?? null
})

const myChosenSecondaryImage = computed(() =>
  secondaryImageSrc(myChosenSecondary.value),
)

const missionScenarioSlug = computed(() =>
  scenario.value?.mode !== 'other' ? (scenario.value?.slug ?? null) : null,
)

watch(
  [missionMode, isCombatEsprit, myChosenSecondaryImage],
  ([mode, combat, image]) => {
    setCustomSide(Boolean(mode && !combat && image))
  },
  { immediate: true },
)

watch(missionMode, (mode) => {
  if (!mode) {
    missionImageViewerOpen.value = false
  }
})

function toggleMissionMode() {
  missionMode.value = !missionMode.value
}

function openMissionSecondaryViewer(slug: string) {
  const items: ImageViewerItem[] = []
  for (const card of myMissionCards.value) {
    const src = secondaryImageSrc(card)
    if (!src) continue
    items.push({ src, alt: card.name, caption: card.name })
  }
  const card = myMissionCards.value.find((item) => item.slug === slug)
  const index = items.findIndex(
    (item) => item.src === secondaryImageSrc(card ?? slug),
  )
  if (items.length === 0) return
  missionImageViewerItems.value = items
  missionImageViewerIndex.value = Math.max(0, index)
  missionImageViewerOpen.value = true
}

function redirectSpectatorToMatchPage(record: MatchRecord) {
  if (record.id <= 0) return false
  if (!authInitialized.value) return false
  if (
    canResumePartie(record, {
      playerName: currentPlayer.value?.name,
      isEditMode: isEditMode.value,
    })
  ) {
    return false
  }
  void router.replace({ name: 'match', params: { id: String(record.id) } })
  return true
}

function hasSecondaryProgress(record: MatchRecord) {
  const p1 = record.player1_secondary_slugs ?? []
  const p2 = record.player2_secondary_slugs ?? []
  return (
    p1.length > 0
    || p2.length > 0
    || Boolean(record.player1_chosen_secondary)
    || Boolean(record.player2_chosen_secondary)
    || (record.secondary_pool_slugs?.length ?? 0) > 0
  )
}

/** Étape à afficher. Un match de coupe déjà renseigné ouvre les secondaires, pas joueurs/scénario. */
function resumeStepFor(record: MatchRecord): PartieStep {
  const stored = (record.partie_step as PartieStep | null) ?? 'scenario'
  const custom = Boolean(record.scenario_other && record.scenario_id == null)
  const fromPack = scenarios.value.find((item) => item.id === record.scenario_id)
  const combat = fromPack?.slug === COMBAT_ESPRIT_SLUG
  const hasScenario = record.scenario_id != null || Boolean(record.scenario_other?.trim())
  const progress = hasSecondaryProgress(record)

  if ((stored === 'secondaires' || stored === 'choix') && custom) return 'lieutenant'
  if (stored === 'secondaires' && (combat || progress)) return 'choix'

  const early = stored === 'joueurs' || stored === 'scenario'
  if (record.tournament_id && early && !record.lieutenant_winner) {
    if (!hasScenario) return 'scenario'
    if (custom) return 'lieutenant'
    if (combat || progress) return 'choix'
    return 'secondaires'
  }

  return STEPS.includes(stored) ? stored : 'scenario'
}

function inferDrawMode(record: MatchRecord, resume: PartieStep): SecondaryDrawMode {
  const fromPack = scenarios.value.find((item) => item.id === record.scenario_id)
  if (fromPack?.slug === COMBAT_ESPRIT_SLUG) return 'draw'
  const p1 = record.player1_secondary_slugs ?? []
  const p2 = record.player2_secondary_slugs ?? []
  if (p1.length === 3 && p2.length === 3) return 'draw'
  if (
    resume === 'choix'
    || p1.length === 1
    || p2.length === 1
    || record.player1_chosen_secondary
    || record.player2_chosen_secondary
  ) {
    return 'manual'
  }
  return 'draw'
}

function hydrateFromMatch(record: MatchRecord) {
  setMatchId(record.id)
  if (record.client_uuid) setClientUuid(record.client_uuid)
  setAdversaire(record.adversaire ?? null)
  setCountsForElo(record.counts_for_elo !== false)
  setJoueurs(
    record.player1,
    record.player1_army_id ?? 0,
    record.player2,
    record.player2_army_id ?? 0,
  )

  if (record.scenario_id != null || record.scenario_other) {
    const fromPack = scenarios.value.find((item) => item.id === record.scenario_id)
    setScenario(
      record.scenario_other
        ? {
            mode: 'other',
            other: record.scenario_other,
            name: record.scenario_name ?? record.scenario_other,
            ...(record.scenario_url ? { url: record.scenario_url } : {}),
          }
        : {
            mode: 'list',
            id: record.scenario_id ?? undefined,
            slug: fromPack?.slug,
            name: record.scenario_name ?? fromPack?.name,
          },
    )
  }

  {
    const p1 = record.player1_secondary_slugs ?? []
    const p2 = record.player2_secondary_slugs ?? []
    setSecondaries(
      p1,
      p2,
      record.player1_chosen_secondary ?? null,
      record.player2_chosen_secondary ?? null,
      record.secondary_pool_slugs ?? [],
    )
    setSecondaryDrawMode(inferDrawMode(record, resumeStepFor(record)))
  }

  if (
    record.lieutenant_winner &&
    record.lieutenant_winner_choice &&
    record.lieutenant_other_choice
  ) {
    setLieutenant({
      winner: record.lieutenant_winner as PartieLieutenant['winner'],
      winnerChoice: record.lieutenant_winner_choice as PartieLieutenant['winnerChoice'],
      otherChoice: record.lieutenant_other_choice as PartieLieutenant['otherChoice'],
    })
  }

  if (
    tournamentMatch.value?.player1_list_slot
    && tournamentMatch.value?.player2_list_slot
  ) {
    tournamentListSlots.value = {
      player1: tournamentMatch.value.player1_list_slot,
      player2: tournamentMatch.value.player2_list_slot,
    }
  }

  const resumeStep = resumeStepFor(record)
  if (STEPS.includes(resumeStep)) goTo(resumeStep)
}

async function loadData() {
  loadingPlayers.value = true
  loadingArmies.value = true
  loadingScenarios.value = true
  loadingSecondaries.value = true

  try {
    try {
      const [loadedPlayers, loadedArmies, pack, loadedSecondaries] = await Promise.all([
        fetchRanking(),
        fetchArmies(),
        fetchScenarioPack(DEFAULT_SCENARIO_PACK_SLUG),
        fetchPackSecondaries(DEFAULT_SCENARIO_PACK_SLUG),
      ])
      players.value = loadedPlayers
      armies.value = loadedArmies
      scenarios.value = pack.scenarios
      secondaries.value = loadedSecondaries
      savePartieCatalog({
        players: loadedPlayers,
        armies: loadedArmies,
        scenarios: pack.scenarios,
        secondaries: loadedSecondaries,
      })
      apiOnline.value = true
    } catch (error) {
      const cached = loadPartieCatalog()
      if (!cached) throw error
      players.value = cached.players
      armies.value = cached.armies
      scenarios.value = cached.scenarios
      secondaries.value = cached.secondaries
      apiOnline.value = false
    }

    const resumeParam = String(route.params.id ?? '')
    if (isClientUuid(resumeParam)) {
      const local = getLocalPartie(resumeParam)
      if (!local) {
        toast.error('Partie locale introuvable.')
        router.replace({ name: 'partie' })
        return
      }
      hydrateFromLocal(local)
      if (isOnline.value && local.server_id) {
        try {
          const record = await fetchMatch(local.server_id)
          if (record.status !== 'in_progress') {
            toast.error('Cette partie est déjà terminée.')
            router.replace(`/matchs/${record.id}`)
            return
          }
          if (redirectSpectatorToMatchPage(record)) return
          hydrateFromMatch(record)
        } catch {
          /* conserver le brouillon local */
        }
      }
      return
    }

    const resumeId = Number(resumeParam)
    if (Number.isFinite(resumeId) && resumeId > 0) {
      const record = await fetchMatch(resumeId)
      if (record.status !== 'in_progress') {
        toast.error('Cette partie est déjà terminée.')
        router.replace(`/matchs/${resumeId}`)
        return
      }
      if (redirectSpectatorToMatchPage(record)) return
      hydrateFromMatch(record)

      let tmId = tournamentMatchId.value
      if (!tmId && record.tournament_id) {
        try {
          const detail = await fetchTournament(record.tournament_id)
          tournamentDetail.value = detail
          const linked = detail.matches.find((m) => m.elo_match_id === record.id)
          if (linked) {
            tournamentMatch.value = linked
            tmId = linked.id
          }
        } catch {
          /* ignore */
        }
      } else if (tmId) {
        await loadTournamentContext(tmId)
      }
    } else {
      reset()
      tournamentDetail.value = null
      tournamentMatch.value = null
    }
  } catch (error) {
    apiOnline.value = false
    toast.error(
      error instanceof Error ? error.message : 'Impossible de charger les données',
    )
  } finally {
    loadingPlayers.value = false
    loadingArmies.value = false
    loadingScenarios.value = false
    loadingSecondaries.value = false
  }
}

async function loadTournamentContext(tmId: number) {
  // On a besoin du tournament_id : le trouver via query only — fetch match tournoi n'existe pas.
  // start-partie a tagué le match ELO avec tournament_id.
  const resumeId = Number(route.params.id)
  if (!Number.isFinite(resumeId)) return
  const record = await fetchMatch(resumeId)
  if (!record.tournament_id) return
  const detail = await fetchTournament(record.tournament_id)
  tournamentDetail.value = detail
  tournamentMatch.value =
    detail.matches.find((m) => m.id === tmId)
    ?? detail.matches.find((m) => m.elo_match_id === resumeId)
    ?? null
}

function drawSecondarySlugs(): { player1: string[]; player2: string[] } {
  if (secondaries.value.length < 3) {
    throw new Error('Pas assez d’objectifs secondaires pour tirer.')
  }
  return {
    player1: shufflePick(secondaries.value, 3).map((item) => item.slug),
    player2: shufflePick(secondaries.value, 3).map((item) => item.slug),
  }
}

async function onJoueursNext(payload: {
  player1: string
  army1: number
  player2: string
  army2: number
  adversaire?: string
  counts_for_elo: boolean
}) {
  if (!isAuthenticated.value || !currentPlayer.value) {
    toast.error('Connectez-vous pour démarrer une partie.')
    login()
    return
  }

  if (isTournamentPartie.value && !isOnline.value) {
    toast.error(COUPE_REQUIRES_NETWORK)
    return
  }

  const player1Name = currentPlayer.value.name
  saving.value = true
  try {
    setAdversaire(payload.adversaire ?? null)
    setCountsForElo(payload.counts_for_elo)
    if (!clientUuid.value) setClientUuid(newClientUuid())
    if (!matchId.value) {
      setJoueurs(player1Name, payload.army1, payload.player2, payload.army2)
      setSecondaries([], [])
      persistDraft({ partie_step: 'scenario' })

      if (!isOnline.value) {
        await router.replace({
          name: 'partie-resume',
          params: { id: clientUuid.value! },
        })
        nextStep()
        return
      }

      const record = await startMatch({
        player1: player1Name,
        player2: payload.player2,
        player1_army_id: payload.army1,
        player2_army_id: payload.army2,
        player1_secondary_slugs: [],
        player2_secondary_slugs: [],
        counts_for_elo: payload.counts_for_elo,
        adversaire: payload.adversaire,
        client_uuid: clientUuid.value!,
      })
      setMatchId(record.id)
      if (record.client_uuid) setClientUuid(record.client_uuid)
      persistDraft({ server_id: record.id, partie_step: 'scenario' })
      await router.replace({ name: 'partie-resume', params: { id: String(record.id) } })
    } else {
      setJoueurs(player1Name, payload.army1, payload.player2, payload.army2)
    }
    nextStep()
  } catch (error) {
    const networkFailure = error instanceof TypeError || !isOnline.value
    if (networkFailure && clientUuid.value && player1.value) {
      await router.replace({
        name: 'partie-resume',
        params: { id: clientUuid.value },
      })
      nextStep()
      return
    }
    toast.error(error instanceof Error ? error.message : 'Impossible de créer la partie')
  } finally {
    saving.value = false
  }
}

async function saveProgress(
  body: Parameters<typeof updateMatchProgress>[1],
  after: () => void,
  errorLabel: string,
) {
  if (isTournamentPartie.value && !isOnline.value) {
    toast.error(COUPE_REQUIRES_NETWORK)
    return
  }
  if (!matchId.value && !clientUuid.value) return
  persistDraft({ partie_step: (body.partie_step as PartieStep | undefined) ?? step.value })
  saving.value = true
  try {
    if (isOnline.value && matchId.value) {
      await updateMatchProgress(matchId.value, body)
    } else if (isOnline.value && clientUuid.value) {
      await syncLocalDraft()
    }
    after()
  } catch (error) {
    if (error instanceof TypeError || !isOnline.value) {
      after()
      return
    }
    toast.error(error instanceof Error ? error.message : errorLabel)
  } finally {
    saving.value = false
  }
}

async function onScenarioNext(value: Parameters<typeof setScenario>[0]) {
  if (!matchId.value && !clientUuid.value) return
  const isCustomScenario = value.mode === 'other'
  const isCombatEspritScenario = !isCustomScenario && value.slug === COMBAT_ESPRIT_SLUG
  const nextPartieStep = isCustomScenario
    ? 'lieutenant'
    : isCombatEspritScenario
      ? 'choix'
      : 'secondaires'
  const body: Parameters<typeof updateMatchProgress>[1] = {
    ...(isCustomScenario
      ? {
          scenario_other: value.other,
          scenario_url: value.url?.trim() || '',
        }
      : { scenario_id: value.id }),
    partie_step: nextPartieStep,
  }

  if (isCustomScenario) {
    setSecondaries([], [])
  } else if (
    isCombatEspritScenario
    && secondariesPlayer1.value.length === 3
    && secondariesPlayer2.value.length === 3
  ) {
    setSecondaries([], [])
  }

  setScenario(value)
  await saveProgress(
    body,
    () => goTo(nextPartieStep),
    'Impossible d’enregistrer le scénario',
  )
}

async function onSecondaryModeNext(mode: SecondaryDrawMode) {
  if (!matchId.value && !clientUuid.value) return
  setSecondaryDrawMode(mode)
  const hadDraw =
    secondariesPlayer1.value.length === 3 && secondariesPlayer2.value.length === 3
  const body: Parameters<typeof updateMatchProgress>[1] = { partie_step: 'choix' }
  let drawn: { player1: string[]; player2: string[] } | null = null

  if (mode === 'manual') {
    if (hadDraw) body.clear_secondary_draws = true
  } else if (!hadDraw) {
    try {
      drawn = drawSecondarySlugs()
    } catch (error) {
      toast.error(
        error instanceof Error ? error.message : 'Impossible de tirer les secondaires',
      )
      return
    }
    body.player1_secondary_slugs = drawn.player1
    body.player2_secondary_slugs = drawn.player2
  }

  await saveProgress(
    body,
    () => {
      if (mode === 'manual' && hadDraw) setSecondaries([], [])
      else if (drawn) setSecondaries(drawn.player1, drawn.player2)
      goTo('choix')
    },
    'Impossible d’enregistrer le tirage des secondaires',
  )
}

async function onSecondairesNext(payload: {
  player1: string[]
  player2: string[]
  chosenPlayer1: string | null
  chosenPlayer2: string | null
  pool: string[] | null
}) {
  if (!matchId.value && !clientUuid.value) return
  const body: Parameters<typeof updateMatchProgress>[1] = {
    player1_chosen_secondary: payload.chosenPlayer1,
    player2_chosen_secondary: payload.chosenPlayer2,
    partie_step: 'lieutenant',
  }
  if (secondariesPlayer1.value.length === 0 || secondariesPlayer2.value.length === 0) {
    body.player1_secondary_slugs = payload.player1
    body.player2_secondary_slugs = payload.player2
  }
  if (payload.pool?.length && secondaryPool.value.length === 0) {
    body.secondary_pool_slugs = payload.pool
  }
  setSecondaries(
    payload.player1,
    payload.player2,
    payload.chosenPlayer1,
    payload.chosenPlayer2,
    payload.pool ?? [],
  )
  await saveProgress(
    body,
    () => nextStep(),
    'Impossible d’enregistrer les secondaires',
  )
}

async function onLieutenantNext(
  value: Parameters<typeof setLieutenant>[0],
  lists?: { player1: number; player2: number },
) {
  if (!matchId.value && !clientUuid.value) return
  setLieutenant(value)
  if (lists) {
    tournamentListSlots.value = lists
  }
  const body: Parameters<typeof updateMatchProgress>[1] = {
    lieutenant_winner: value.winner,
    lieutenant_winner_choice: value.winnerChoice,
    lieutenant_other_choice: value.otherChoice,
    partie_step: 'resultat',
  }
  if (lists) {
    body.player1_list_slot = lists.player1
    body.player2_list_slot = lists.player2
  }
  await saveProgress(
    body,
    () => nextStep(),
    'Impossible d’enregistrer le jet de lieutenant',
  )
}

function updateScores(value: typeof scores.value) {
  scores.value = value
  persistDraft()
}

function onRecorded() {
  if (clientUuid.value) removeLocalPartie(clientUuid.value)
  reset()
}

async function onCompleteLocal(
  complete: {
    outcome: MatchOutcome
    player1_objectives: number
    player1_survivors: number
    player2_objectives: number
    player2_survivors: number
  },
  ack?: (serverAccepted: boolean) => void,
) {
  persistDraft({ complete, partie_step: 'resultat' })
  saving.value = true
  try {
    if (isOnline.value) {
      const record = await syncLocalDraft()
      if (record && record.status === 'completed' && record.id > 0) {
        ack?.(true)
        toast.success(
          record.counts_for_elo === false
            ? 'Résultat enregistré'
            : `${record.player1} ${Math.round(record.player1_old)} → ${Math.round(record.player1_new)} | ${record.player2} ${Math.round(record.player2_old)} → ${Math.round(record.player2_new)}`,
        )
        await waitConfirmationAck()
        if (clientUuid.value) removeLocalPartie(clientUuid.value)
        reset()
        await router.push(`/matchs/${record.id}`)
        return
      }
    }
    ack?.(false)
    toast.success(
      'Résultat enregistré localement. L’ELO sera calculé par le serveur à la synchro.',
    )
    reset()
    await router.push('/matchs')
  } catch (error) {
    if (error instanceof TypeError || !isOnline.value) {
      ack?.(false)
      toast.success(
        'Résultat enregistré localement. L’ELO sera calculé par le serveur à la synchro.',
      )
      reset()
      await router.push('/matchs')
      return
    }
    ack?.(false)
    toast.error(error instanceof Error ? error.message : 'Impossible d’enregistrer le résultat')
  } finally {
    saving.value = false
  }
}

function abandonPartie() {
  if (stepIndex.value === 0 && !matchId.value) {
    router.push('/classement')
    return
  }
  if (window.confirm('Quitter cette partie ? Elle restera disponible dans vos parties en cours.')) {
    const id = matchId.value
    const tournamentId = tournamentMatch.value?.tournament_id ?? tournamentDetail.value?.id
    reset()
    if (tournamentId) {
      router.push(`/tournoi/${tournamentId}`)
    } else {
      router.push(id ? '/matchs' : '/classement')
    }
  }
}

async function deletePartie() {
  if (!isAdmin.value || !matchId.value) return
  if (!window.confirm('Supprimer définitivement cette partie en cours ?')) return

  deleting.value = true
  try {
    const deletedId = matchId.value
    await deleteMatch(deletedId)
    removeLocalPartiesForServerId(deletedId)
    if (clientUuid.value) removeLocalPartie(clientUuid.value)
    toast.success('Partie supprimée')
    reset()
    router.push('/matchs')
  } catch (error) {
    toast.error(error instanceof Error ? error.message : 'Suppression impossible')
  } finally {
    deleting.value = false
  }
}

onMounted(loadData)

watch(
  () => String(route.params.id ?? ''),
  (next, prev) => {
    if (next !== prev) void loadData()
  },
)

watch(
  [authInitialized, isEditMode, () => currentPlayer.value?.name, matchId],
  () => {
    if (!authInitialized.value || !matchId.value) return
    if (
      canResumePartie(
        {
          player1: player1.value?.name ?? '',
          player2: player2.value?.name ?? '',
          status: 'in_progress',
        },
        {
          playerName: currentPlayer.value?.name,
          isEditMode: isEditMode.value,
        },
      )
    ) {
      return
    }
    void router.replace({ name: 'match', params: { id: String(matchId.value) } })
  },
)

watch(isOnline, async (online) => {
  if (!online || isTournamentPartie.value) return
  try {
    const { synced } = await flushPartieOutbox()
    if (synced.some((record) => record.status === 'completed')) {
      toast.success('Parties hors ligne synchronisées. ELO calculé par le serveur.')
    }
  } catch {
    /* ignore */
  }
})
</script>

<template>
  <div class="page-stack">
    <section class="page-header">
      <div class="flex flex-col gap-4 sm:flex-row sm:items-end sm:justify-between">
        <div class="space-y-2">
          <div class="flex flex-wrap items-center gap-3">
            <h1 class="page-title">
              <template v-if="isTournamentPartie">Partie de tournoi</template>
              <template v-else>Partie</template>
              <span v-if="matchId"> #{{ matchId }}</span>
              <span v-else-if="clientUuid" class="text-muted-foreground"> hors ligne</span>
            </h1>
            <Button
              v-if="canShowMission"
              type="button"
              size="sm"
              :variant="missionMode ? 'outline' : 'default'"
              @click="toggleMissionMode"
            >
              <ArrowLeft v-if="missionMode" class="size-4" />
              <Eye v-else class="size-4" />
              {{ missionMode ? 'Retour à la saisie' : 'Ma mission' }}
            </Button>
          </div>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <Button
            v-if="isAdmin && matchId"
            type="button"
            variant="destructive"
            size="sm"
            :disabled="deleting"
            @click="deletePartie"
          >
            <Trash2 class="size-4" />
            {{ deleting ? 'Suppression…' : 'Supprimer' }}
          </Button>
          <Button type="button" variant="outline" size="sm" @click="abandonPartie">
            Quitter
          </Button>
        </div>
      </div>
    </section>

    <Alert
      v-if="isTournamentPartie && !isOnline"
      variant="destructive"
      class="neon-panel-accent"
    >
      <AlertTitle>Connexion requise</AlertTitle>
      <AlertDescription>
        {{ COUPE_REQUIRES_NETWORK }}
      </AlertDescription>
    </Alert>

    <Alert
      v-else-if="!isOnline || !apiOnline"
      class="neon-panel-accent"
    >
      <AlertTitle>{{ isOnline ? 'Serveur injoignable' : 'Mode hors ligne' }}</AlertTitle>
      <AlertDescription>
        <template v-if="players.length">
          Vous pouvez consulter le cache et saisir une partie amicale ou classée.
          L’ELO sera calculé par le serveur à la synchro.
        </template>
        <template v-else>
          Lancez le serveur Rust avec
          <code class="rounded bg-muted px-1 py-0.5">cargo run --bin poissonnerie-server</code>
          puis rechargez la page.
        </template>
      </AlertDescription>
    </Alert>

    <Alert
      v-if="!isAuthenticated || !currentPlayer"
      variant="destructive"
      class="neon-panel-accent"
    >
      <AlertTitle>Connexion requise</AlertTitle>
      <AlertDescription>
        Le joueur 1 est toujours votre profil. Connectez-vous avec Discord et assurez-vous
        qu'un joueur Poissonnerie est bien lié à votre compte.
        <Button
          v-if="!isAuthenticated"
          type="button"
          size="sm"
          class="ml-3"
          @click="login"
        >
          Connexion Discord
        </Button>
      </AlertDescription>
    </Alert>

    <Teleport defer to="#app-side-panel">
      <div
        v-if="missionMode && !isCombatEsprit && myChosenSecondaryImage"
        class="flex h-full min-h-0 flex-col items-center justify-center gap-3 p-2"
      >
        <img
          :src="myChosenSecondaryImage"
          :alt="myChosenSecondary?.name ?? 'Objectif secondaire'"
          class="poissonnerie-side-image max-h-full w-auto cursor-zoom-in object-contain"
          @click="
            openMissionSecondaryViewer(myChosenSecondary?.slug ?? '')
          "
        />
        <p
          v-if="myChosenSecondary"
          class="text-center font-display text-sm font-semibold tracking-wide text-foreground"
        >
          {{ myChosenSecondary.name }}
        </p>
      </div>
    </Teleport>

    <template v-if="missionMode">
      <div class="page-panel-scroll min-h-0 flex-1 overflow-y-auto">
        <template v-if="isCombatEsprit">
          <Card class="neon-panel">
            <CardHeader>
              <CardTitle>Ma mission</CardTitle>
              <CardDescription>
                Vos trois objectifs secondaires — Le combat de l'esprit
              </CardDescription>
            </CardHeader>
            <CardContent>
              <SecondaryCardGrid
                v-if="myMissionCards.length > 0"
                :secondaries="myMissionCards"
                viewable
                @view="openMissionSecondaryViewer"
              />
              <p v-else class="text-sm text-muted-foreground">
                Objectifs secondaires indisponibles.
              </p>
            </CardContent>
          </Card>
        </template>
        <template v-else-if="missionScenarioSlug">
          <ScenarioDetailView :slug="missionScenarioSlug" />
        </template>
        <Card v-else class="neon-panel">
          <CardHeader>
            <CardTitle>Ma mission</CardTitle>
          </CardHeader>
          <CardContent class="space-y-2">
            <p class="text-sm text-muted-foreground">
              {{
                scenario?.name || scenario?.other || 'Scénario personnalisé'
              }}
              — détail du pack indisponible pour ce scénario.
            </p>
            <a
              v-if="scenario?.url"
              :href="externalHref(scenario.url)"
              target="_blank"
              rel="noopener noreferrer"
              class="inline-block text-sm font-medium text-primary hover:underline"
            >
              Voir le scénario
            </a>
          </CardContent>
        </Card>
      </div>
    </template>

    <template v-else>
      <PartieStepper class="shrink-0" :steps="activeSteps" :current-index="stepIndex" />

      <div class="page-panel-scroll min-h-0 flex-1 overflow-y-auto">
        <Card class="neon-panel">
          <CardHeader>
            <CardTitle class="flex items-center gap-2">
              <Play class="size-5 text-primary" />
              {{
                step === 'joueurs'
                  ? 'Joueurs et sectorielles'
                  : step === 'scenario'
                    ? 'Choix du scénario'
                    : step === 'secondaires'
                      ? 'Objectifs secondaires'
                      : step === 'choix'
                        ? 'Choix du secondaire'
                        : step === 'lieutenant'
                          ? 'Jet de lieutenant'
                          : 'Résultat'
              }}
            </CardTitle>
            <CardDescription v-if="player1 && player2 && step !== 'joueurs'">
              {{ matchupLabel }}
            </CardDescription>
          </CardHeader>
          <CardContent>
            <PartieStepJoueurs
              v-if="step === 'joueurs'"
              :players="players"
              :armies="armies"
              :loading="loadingPlayers || saving"
              :armies-loading="loadingArmies"
              :locked-player1-name="currentPlayer?.name"
              :initial-player1="player1?.name"
              :initial-player2="player2?.name"
              :initial-army1="player1?.armyId"
              :initial-army2="player2?.armyId"
              @next="onJoueursNext"
            />

            <PartieStepScenario
              v-else-if="step === 'scenario'"
              :scenarios="scenarios"
              :loading="loadingScenarios || saving"
              :initial="scenario"
              @back="prevStep"
              @next="onScenarioNext"
            />

            <PartieStepModeSecondaires
              v-else-if="step === 'secondaires'"
              :initial-mode="secondaryDrawMode"
              :loading="loadingSecondaries || saving"
              @back="prevStep"
              @next="onSecondaryModeNext"
            />

            <PartieStepSecondaires
              v-else-if="step === 'choix' && player1 && player2"
              :player1-name="player1.name"
              :player2-name="player2.name"
              :scenario-slug="scenario?.slug"
              :secondaries="secondaries"
              :loading="loadingSecondaries || saving"
              :manual-selection="secondaryDrawMode === 'manual'"
              :initial-player1="secondariesPlayer1"
              :initial-player2="secondariesPlayer2"
              :initial-chosen-player1="chosenSecondaryPlayer1"
              :initial-chosen-player2="chosenSecondaryPlayer2"
              :initial-pool="secondaryPool"
              @back="prevStep"
              @next="onSecondairesNext"
            />

            <PartieStepLieutenant
              v-else-if="step === 'lieutenant' && player1 && player2"
              :player1-display-name="player1DisplayName"
              :player2-display-name="player2DisplayName"
              :initial="lieutenant"
              :tournament-mode="isTournamentPartie"
              :player1-has-list2="player1HasList2"
              :player2-has-list2="player2HasList2"
              :list-label="tournamentListLabel"
              :initial-list1="tournamentListSlots?.player1 ?? tournamentMatch?.player1_list_slot"
              :initial-list2="tournamentListSlots?.player2 ?? tournamentMatch?.player2_list_slot"
              @back="prevStep"
              @next="onLieutenantNext"
            />

            <PartieStepResultat
              v-else-if="step === 'resultat' && player1 && player2 && scenario && (matchId || clientUuid)"
              :match-id="matchId"
              :require-online="isTournamentPartie"
              :is-online="isOnline"
              :player1="player1"
              :player2="player2"
              :scenario="scenario"
              :scores="scores"
              :resolved-outcome="resolvedOutcome"
              :tournament-match-id="tournamentMatch?.id ?? tournamentMatchId"
              :tournament-id="tournamentMatch?.tournament_id ?? tournamentDetail?.id"
              :player1-has-list2="player1HasList2"
              :player2-has-list2="player2HasList2"
              :list-label="tournamentListLabel"
              :player1-list-slot="tournamentListSlots?.player1 ?? tournamentMatch?.player1_list_slot"
              :player2-list-slot="tournamentListSlots?.player2 ?? tournamentMatch?.player2_list_slot"
              @back="prevStep"
              @update:scores="updateScores"
              @recorded="onRecorded"
              @submit-local="onCompleteLocal"
            />
          </CardContent>
        </Card>
      </div>
    </template>

    <ImageViewer
      v-model:open="missionImageViewerOpen"
      v-model:index="missionImageViewerIndex"
      :items="missionImageViewerItems"
    />
  </div>
</template>
