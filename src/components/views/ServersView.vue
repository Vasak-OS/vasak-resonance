<script setup lang="ts">
import { listen } from '@tauri-apps/api/event';
import { useI18n } from '@vasakgroup/tauri-plugin-i18n';
import {
	ActionButton,
	AlertMessage,
	Badge,
	EmptyState,
	FormGroup,
	LoadingState,
	SearchField,
	SegmentedControl,
	type SegmentedOption,
	ThemeIcon,
} from '@vasakgroup/vue-libvasak';
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { useRouter } from 'vue-router';
import { RecycleScroller } from 'vue-virtual-scroller';
import { useVisibleColumns } from '@/composables/useVisibleColumns';
import {
	type AlbumOrder,
	type AlbumWithSongs,
	getSubsonicAlbum,
	getSubsonicAlbums,
	getSubsonicStatus,
	type RemoteAlbum,
	type RemoteSong,
	type SearchResults,
	searchSubsonic,
} from '@/services/subsonic.service';
import { usePlayerStore } from '@/stores/player';
import { inRows } from '@/tools/lists';

const { t } = useI18n();
const router = useRouter();
const player = usePlayerStore();

/** Cuántos álbumes trae el backend por página; si llega menos, no hay más. */
const PAGE_SIZE = 100;

/** Lo que tarda la búsqueda en lanzarse tras la última tecla. */
const SEARCH_DEBOUNCE_MS = 300;

const checking = ref(true);
const configured = ref(false);
const loading = ref(false);
/** La búsqueda (y su espera de debounce) tiene su indicador, separado del de los álbumes. */
const searchLoading = ref(false);
const loadingMore = ref(false);
const error = ref('');

const albums = ref<RemoteAlbum[]>([]);
const hasMore = ref(false);
const order = ref<AlbumOrder>('alphabeticalByName');

const searchQuery = ref('');
const results = ref<SearchResults | null>(null);

const openAlbum = ref<AlbumWithSongs | null>(null);
const loadingAlbum = ref(false);

const bufferingSongId = ref<string | null>(null);
const lastPlayedId = ref<string | null>(null);

const orderOptions = computed<SegmentedOption<AlbumOrder>[]>(() => [
	{ label: t('servers.orderAlphabetical'), value: 'alphabeticalByName' },
	{ label: t('servers.orderNewest'), value: 'newest' },
	{ label: t('servers.orderRecent'), value: 'recent' },
	{ label: t('servers.orderFrequent'), value: 'frequent' },
	{ label: t('servers.orderRandom'), value: 'random' },
]);

const searching = computed(() => searchQuery.value.trim().length > 0);

const columns = useVisibleColumns([
	{ from: 768, columns: 2 },
	{ from: 1024, columns: 3 },
]);

const albumRows = computed(() => inRows(albums.value, columns.value, (album) => album.id));

/**
 * Lo que mide una fila de la cuadrícula, contando el hueco de abajo: 80 de
 * tarjeta más los 12 del `pb-3`. El scroller coloca con este número, así que
 * tiene que coincidir con lo que dibuja el CSS.
 */
const ROW_HEIGHT = 92;

const errorMessage = (key: string, err: unknown) =>
	t(key).replace('{0}', () => (err instanceof Error ? err.message : String(err)));

const formatDuration = (seconds: number): string => {
	const total = Math.max(0, Math.round(seconds));
	const minutes = Math.floor(total / 60);
	const rest = String(total % 60).padStart(2, '0');
	return `${minutes}:${rest}`;
};

const trackCount = (album: RemoteAlbum): string =>
	t(album.song_count === 1 ? 'albums.trackCountOne' : 'albums.trackCountOther').replace(
		'{0}',
		String(album.song_count)
	);

const goToSettings = () => {
	void router.push({ name: 'settings' });
};

/**
 * Generación de la colección de álbumes: sube cada vez que arranca una nueva
 * (otro orden, recarga). Las respuestas de lista y de paginación de una
 * generación anterior se descartan.
 */
let albumsGen = 0;

async function loadAlbums() {
	const gen = ++albumsGen;
	loading.value = true;
	loadingMore.value = false;
	error.value = '';
	try {
		const page = await getSubsonicAlbums(order.value, 0);
		if (gen !== albumsGen) {
			return;
		}
		albums.value = page;
		hasMore.value = page.length >= PAGE_SIZE;
	} catch (err) {
		if (gen !== albumsGen) {
			return;
		}
		albums.value = [];
		hasMore.value = false;
		error.value = errorMessage('servers.loadError', err);
		console.error('Subsonic albums error:', err);
	} finally {
		if (gen === albumsGen) {
			loading.value = false;
		}
	}
}

async function loadMore() {
	if (loadingMore.value || !hasMore.value) {
		return;
	}
	const gen = albumsGen;
	loadingMore.value = true;
	try {
		const page = await getSubsonicAlbums(order.value, albums.value.length);
		if (gen !== albumsGen) {
			return;
		}
		albums.value = [...albums.value, ...page];
		hasMore.value = page.length >= PAGE_SIZE;
	} catch (err) {
		if (gen === albumsGen) {
			error.value = errorMessage('servers.loadError', err);
		}
	} finally {
		if (gen === albumsGen) {
			loadingMore.value = false;
		}
	}
}

const selectOrder = (value: AlbumOrder) => {
	order.value = value;
	void loadAlbums();
};

let searchTimer: ReturnType<typeof setTimeout> | null = null;
/** Para descartar la respuesta de una búsqueda que ya no es la última. */
let searchSeq = 0;

async function runSearch(query: string) {
	const seq = ++searchSeq;
	searchLoading.value = true;
	error.value = '';
	try {
		const found = await searchSubsonic(query);
		if (seq === searchSeq) {
			results.value = found;
		}
	} catch (err) {
		if (seq === searchSeq) {
			results.value = null;
			error.value = errorMessage('servers.searchError', err);
		}
	} finally {
		if (seq === searchSeq) {
			searchLoading.value = false;
		}
	}
}

watch(searchQuery, (value) => {
	if (searchTimer) {
		clearTimeout(searchTimer);
	}
	const query = value.trim();
	// Invalida de inmediato la búsqueda en vuelo: su respuesta ya no es de esta consulta.
	searchSeq++;
	results.value = null;
	error.value = '';
	if (!query) {
		searchLoading.value = false;
		return;
	}
	// Durante la espera del debounce se muestra el indicador, no resultados viejos ni «sin resultados».
	searchLoading.value = true;
	searchTimer = setTimeout(() => void runSearch(query), SEARCH_DEBOUNCE_MS);
});

async function openAlbumDetail(album: RemoteAlbum) {
	loadingAlbum.value = true;
	error.value = '';
	try {
		openAlbum.value = await getSubsonicAlbum(album.id);
	} catch (err) {
		error.value = errorMessage('servers.albumError', err);
	} finally {
		loadingAlbum.value = false;
	}
}

const closeAlbum = () => {
	openAlbum.value = null;
	error.value = '';
};

/** Reproduce desde la pista elegida y deja las siguientes de `list` en la cola. */
async function handlePlay(song: RemoteSong, list: RemoteSong[]) {
	bufferingSongId.value = song.id;
	lastPlayedId.value = song.id;
	error.value = '';
	try {
		const start = list.findIndex((candidate) => candidate.id === song.id);
		await player.playRemoteList(start >= 0 ? list.slice(start) : [song]);
		// El indicador sigue hasta que llega el evento de reproducción.
	} catch (err) {
		bufferingSongId.value = null;
		error.value = errorMessage('servers.playError', err);
		console.error(err);
	}
}

let unlistenPlayback: (() => void) | null = null;

onMounted(async () => {
	try {
		const status = await getSubsonicStatus();
		configured.value = status.configured;
	} catch (err) {
		error.value = errorMessage('servers.loadError', err);
	} finally {
		checking.value = false;
	}

	if (configured.value) {
		await loadAlbums();
	}

	unlistenPlayback = await listen('audio-playback-progress', (event) => {
		const payload = (event as { payload?: { is_playing?: boolean } }).payload;
		if (payload?.is_playing && bufferingSongId.value) {
			bufferingSongId.value = null;
		}
	});
});

onBeforeUnmount(() => {
	if (searchTimer) {
		clearTimeout(searchTimer);
	}
	unlistenPlayback?.();
});
</script>

<template>
	<div class="flex h-full min-w-0 flex-col gap-4 overflow-hidden">
		<div v-if="checking" class="flex h-full items-center justify-center">
			<LoadingState :label="t('servers.loading')" />
		</div>

		<!-- Sin servidor: se invita a configurarlo en Ajustes. -->
		<div v-else-if="!configured" class="flex h-full items-center justify-center px-4">
			<EmptyState :title="t('servers.notConfiguredTitle')" :note="t('servers.notConfiguredHint')">
				<ActionButton :label="t('servers.openSettings')" icon="preferences-system-symbolic" @click="goToSettings" />
			</EmptyState>
		</div>

		<!-- Un álbum abierto, con sus pistas -->
		<template v-else-if="openAlbum">
			<div class="flex min-w-0 flex-wrap items-center gap-3 px-4 pt-4">
				<ActionButton :label="t('servers.back')" icon="go-previous-symbolic" variant="secondary" @click="closeAlbum" />
				<div class="min-w-0 flex-1">
					<h1 class="truncate text-lg font-semibold text-tx-main">{{ openAlbum.album.name }}</h1>
					<p class="truncate text-xs text-tx-muted">{{ openAlbum.album.artist }}</p>
				</div>
			</div>

			<AlertMessage v-if="error" class="mx-4 rounded-corner-m border" variant="banner" tone="error" icon="auto">
				{{ error }}
			</AlertMessage>

			<ul class="grid min-h-0 flex-1 content-start gap-1.5 overflow-y-auto px-4 pb-4">
				<li
					v-for="song in openAlbum.songs"
					:key="song.id"
					class="flex min-h-8 min-w-0 items-center gap-2 rounded-corner-m border border-transparent px-2 py-1 transition-colors duration-200 ease-ui hover:bg-ui-hover"
					:class="lastPlayedId === song.id ? 'bg-ui-selected-accent' : ''"
				>
					<button type="button" class="flex min-w-0 flex-1 cursor-pointer items-center gap-2 rounded-corner-s text-left focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ui-focus" @click="handlePlay(song, openAlbum.songs)">
						<span v-if="song.track_no > 0" class="w-6 shrink-0 text-right text-xs tabular-nums text-tx-muted">
							{{ song.track_no }}
						</span>
						<p class="min-w-0 flex-1 truncate text-sm text-tx-main">{{ song.title }}</p>
						<span class="shrink-0 text-xs tabular-nums text-tx-muted">{{ formatDuration(song.duration) }}</span>
					</button>
					<ActionButton
						label=""
						:icon-alt="t('common.play')"
						:title="t('common.play')"
						icon="media-playback-start"
						variant="ghost"
						size="sm"
						:loading="bufferingSongId === song.id"
						stop-propagation
						@click="handlePlay(song, openAlbum.songs)"
					/>
				</li>
			</ul>
		</template>

		<!-- La biblioteca del servidor -->
		<template v-else>
			<div class="flex flex-col gap-2 px-4 pt-4">
				<h1 class="text-2xl font-bold">{{ t('servers.title') }}</h1>

				<SegmentedControl
					v-if="!searching"
					:model-value="order"
					:options="orderOptions"
					:label="t('servers.orderLabel')"
					variant="chips"
					@change="selectOrder"
				/>

				<FormGroup class="flex-1" :label="t('common.search')" variant="eyebrow">
					<SearchField v-model="searchQuery" :label="t('common.search')" :placeholder="t('servers.searchPlaceholder')" />
				</FormGroup>
			</div>

			<AlertMessage v-if="error" class="mx-4 rounded-corner-m border" variant="banner" tone="error" icon="auto">
				{{ error }}
				<template #actions>
					<ActionButton
						:label="loading || searchLoading ? t('servers.retrying') : t('servers.retry')"
						:loading="loading || searchLoading"
						variant="secondary"
						size="sm"
						@click="searching ? runSearch(searchQuery.trim()) : loadAlbums()"
					/>
				</template>
			</AlertMessage>

			<div class="min-h-0 flex-1 overflow-hidden px-4">
				<div v-if="searching ? searchLoading || loadingAlbum : loading || loadingAlbum" class="flex h-full items-center justify-center">
					<LoadingState :label="t('servers.loading')" />
				</div>

				<!-- Resultados de búsqueda: pocos, así que sin virtualizar. -->
				<div v-else-if="searching" class="h-full overflow-y-auto pb-4">
					<EmptyState
						v-if="!results || (results.albums.length === 0 && results.songs.length === 0)"
						:title="t('servers.noResults')"
					/>
					<template v-else>
						<section v-if="results.albums.length" class="mb-4">
							<h2 class="mb-2 text-xs uppercase tracking-[0.14em] text-tx-muted">{{ t('servers.albumsHeading') }}</h2>
							<div class="grid gap-3" :style="{ gridTemplateColumns: `repeat(${columns}, minmax(0, 1fr))` }">
								<button
									type="button"
									v-for="album in results.albums"
									:key="album.id"
									class="flex h-[80px] w-full text-left min-w-0 cursor-pointer items-center gap-3 overflow-hidden rounded-corner-l border border-ui-line bg-ui-surface/70 p-3 transition-colors duration-200 ease-ui hover:bg-ui-hover focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ui-focus"
									@click="openAlbumDetail(album)"
								>
									<span class="flex size-12 shrink-0 items-center justify-center rounded-corner-m bg-ui-selected-accent">
										<ThemeIcon name="folder-music-symbolic" type="symbol" :size="24" :alt="t('servers.albumIconAlt')" />
									</span>
									<span class="block min-w-0 flex-1">
										<span class="block truncate text-sm font-semibold">{{ album.name }}</span>
										<span class="block truncate text-xs text-tx-muted">{{ album.artist || t('common.unknownArtist') }}</span>
									</span>
								</button>
							</div>
						</section>

						<section v-if="results.songs.length">
							<h2 class="mb-2 text-xs uppercase tracking-[0.14em] text-tx-muted">{{ t('servers.songsHeading') }}</h2>
							<ul class="grid gap-1.5">
								<li
									v-for="song in results.songs"
									:key="song.id"
									class="flex min-h-8 min-w-0 items-center gap-2 rounded-corner-m border border-transparent px-2 py-1 transition-colors duration-200 ease-ui hover:bg-ui-hover"
									:class="lastPlayedId === song.id ? 'bg-ui-selected-accent' : ''"
								>
									<button type="button" class="flex min-w-0 flex-1 cursor-pointer items-center gap-2 rounded-corner-s text-left focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ui-focus" @click="handlePlay(song, results.songs)">
										<div class="min-w-0 flex-1">
											<p class="truncate text-sm text-tx-main">{{ song.title }}</p>
											<p class="truncate text-xs text-tx-muted">{{ song.artist }} · {{ song.album }}</p>
										</div>
										<span class="shrink-0 text-xs tabular-nums text-tx-muted">{{ formatDuration(song.duration) }}</span>
									</button>
									<ActionButton
										label=""
										:icon-alt="t('common.play')"
										:title="t('common.play')"
										icon="media-playback-start"
										variant="ghost"
										size="sm"
										:loading="bufferingSongId === song.id"
										stop-propagation
										@click="handlePlay(song, results.songs)"
									/>
								</li>
							</ul>
						</section>
					</template>
				</div>

				<div v-else-if="albums.length === 0" class="flex h-full items-center justify-center">
					<EmptyState :title="t('servers.empty')" />
				</div>

				<div v-else class="flex h-full min-h-0 flex-col gap-2">
					<RecycleScroller
						:items="albumRows"
						key-field="key"
						:item-size="ROW_HEIGHT"
						class="min-h-0 flex-1"
						v-slot="{ item: row }"
					>
						<div class="grid gap-3 pb-3" :style="{ gridTemplateColumns: `repeat(${columns}, minmax(0, 1fr))` }">
							<button
								type="button"
								v-for="album in row.items"
								:key="album.id"
								class="flex h-[80px] w-full text-left min-w-0 cursor-pointer items-center gap-3 overflow-hidden rounded-corner-l border border-ui-line bg-ui-surface/70 p-3 transition-colors duration-200 ease-ui hover:bg-ui-hover focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ui-focus"
								@click="openAlbumDetail(album)"
							>
								<!-- Sin dirección de portada utilizable desde la ventana: el icono. -->
								<span class="flex size-12 shrink-0 items-center justify-center rounded-corner-m bg-ui-selected-accent">
									<ThemeIcon name="folder-music-symbolic" type="symbol" :size="24" :alt="t('servers.albumIconAlt')" />
								</span>
								<span class="block min-w-0 flex-1">
									<span class="block truncate text-sm font-semibold">{{ album.name }}</span>
									<span class="block truncate text-xs text-tx-muted">{{ album.artist || t('common.unknownArtist') }}</span>
									<span class="mt-1 flex min-w-0 flex-wrap gap-1">
										<Badge v-if="album.year">{{ album.year }}</Badge>
										<Badge>{{ trackCount(album) }}</Badge>
									</span>
								</span>
							</button>
						</div>
					</RecycleScroller>

					<div v-if="hasMore" class="flex shrink-0 justify-center pb-2">
						<ActionButton
							:label="t('servers.loadMore')"
							variant="secondary"
							size="sm"
							:loading="loadingMore"
							@click="loadMore"
						/>
					</div>
				</div>
			</div>
		</template>
	</div>
</template>
