import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { useI18n } from '@vasakgroup/tauri-plugin-i18n';
import type { NoticeTone, ToastNotice } from '@vasakgroup/vue-libvasak';
import { defineStore } from 'pinia';
import { computed, ref, shallowRef, watch } from 'vue';
import { devLog } from '@/composables/useDevLog';
import { fetchAlbumCover } from '@/services/album-cover.service';
import { enviarPresencia, limpiarPresencia, presenciaActiva } from '@/services/discord.service';
import {
	type DroppedPlaybackTrack,
	getPlaybackSnapshot,
	handleDroppedFile,
	listLibraryTracks,
	type NowPlayingMetadata,
	type PlaybackProgressEvent,
	pausePlayback,
	playFile,
	resumePlayback,
	saveLibraryTrack,
	seekPlayback,
	setNextTrack,
	setPlaybackVolume,
	stopPlayback as stopPlaybackCommand,
} from '@/services/player.service';
import { playSubsonicSong, type RemoteSong } from '@/services/subsonic.service';
import {
	createQueueEntries,
	createRemoteQueueEntry,
	elegirSiguiente,
	findQueueEntry,
	isRemotePath,
	moveQueueEntry,
	persistableQueuePaths,
	type QueueEntry,
	queuePaths,
	type Repeticion,
	removeQueueEntry,
} from '@/stores/playerQueue';
import { useSettingsStore } from '@/stores/settings';
import { type EstadoParaDiscord, hayQueAvisar } from '@/tools/discordPresence';

/**
 * Cuánto queda en pantalla el aviso de un corte remoto. Más largo que el aviso
 * de «agregado a favoritos» (2,6 s): es algo que salió mal y el usuario puede
 * estar sin mirar la ventana cuando pasa.
 */
const REMOTE_INTERRUPTED_TOAST_MS = 6000;

export const usePlayerStore = defineStore('player', () => {
	const { t } = useI18n();
	const settingsStore = useSettingsStore();
	const currentTrack = ref<DroppedPlaybackTrack | null>(null);
	const currentPath = ref<string | null>(null);
	/**
	 * La cola de verdad. Cada entrada tiene identidad propia para que el menú
	 * del clic derecho siga apuntando a la canción que se señaló aunque la cola
	 * avance mientras el menú está abierto.
	 */
	const queueEntries = ref<QueueEntry[]>([]);
	/** Las rutas de la cola, para todo lo que sólo necesita saber qué suena. */
	const queue = computed(() => queuePaths(queueEntries.value));
	const history = ref<string[]>([]);
	/**
	 * La pista de servidor que suena, o `null` si suena un archivo local. El
	 * backend emite su identidad (`subsonic:<fuente>:<id>`) como `currentPath`,
	 * que no se parece a la clave de la entrada de la cola: por eso se guarda
	 * acá la pista misma, para poder re-encolarla en «repetir todo».
	 */
	const currentRemote = ref<RemoteSong | null>(null);
	const favoritePaths = ref<string[]>([]);
	const trackCacheByPath = shallowRef<Record<string, DroppedPlaybackTrack>>({});
	const positionSeconds = ref(0);
	const durationSeconds = ref<number | null>(null);
	const isPlaying = ref(false);
	const isPaused = ref(false);
	const volume = ref(1);
	const busy = ref(false);
	const isAdvancingQueue = ref(false);
	const lastAutoAdvancedPath = ref<string | null>(null);
	const error = ref('');
	const isDragOver = ref(false);
	const globalBadgeMessage = ref('');
	const globalBadgeTone = ref<NoticeTone>('info');
	const isScanning = ref(false);
	let globalBadgeTimeout: number | null = null;
	let unlistenProgress: UnlistenFn | null = null;
	let unlistenTrackFinished: UnlistenFn | null = null;
	let unlistenTrackInterrupted: UnlistenFn | null = null;
	let unlistenCrossfade: UnlistenFn | null = null;
	let unlistenMprisNext: UnlistenFn | null = null;
	let unlistenMprisPrevious: UnlistenFn | null = null;
	let unlistenMprisStop: UnlistenFn | null = null;
	let unlistenMprisModos: UnlistenFn[] = [];
	let beforeUnloadHandler: (() => void) | null = null;
	const playbackStorage = ref<any | null>(null);

	const initPlaybackStorage = async () => {
		try {
			if (!playbackStorage.value) {
				const filePath = 'resonance-playback.json';
				try {
					const plugin = await import('@tauri-apps/plugin-store');
					playbackStorage.value = await new plugin.LazyStore(filePath);
					await playbackStorage.value.save();
				} catch (err) {
					console.warn(
						'[initPlaybackStorage] plugin-store not available, fallback to localStorage',
						err
					);
				}
			}
		} catch (err) {
			console.error('[initPlaybackStorage] failed:', err);
		}
	};

	const progressPercent = computed(() => {
		if (!durationSeconds.value || durationSeconds.value <= 0) {
			return 0;
		}
		return Math.min(100, (positionSeconds.value / durationSeconds.value) * 100);
	});

	const hasTrack = computed(() => Boolean(currentPath.value));
	// A station is identified by its URL, which is now what the backend reports
	// as the current path — it used to report nothing at all for radio, which is
	// why the transport controls did not work while one played.
	const isStream = computed(() => {
		const path = currentPath.value ?? currentTrack.value?.path ?? '';
		return path.startsWith('http://') || path.startsWith('https://');
	});
	// Una pista de servidor (Subsonic) llega por una tubería y su identidad es
	// `subsonic:<fuente>:<id>`, no un archivo: todavía no se puede saltar en
	// ella, así que la barra de posición va deshabilitada. Se mira la ruta que
	// reporta el backend, que es la fuente de verdad de lo que suena.
	const isRemote = computed(() => isRemotePath(currentPath.value));
	const queuedCount = computed(() => queue.value.length);
	const trackCacheList = computed(() => Object.values(trackCacheByPath.value));
	const favoriteEntries = computed(() =>
		favoritePaths.value.map((path) => ({
			path,
			metadata: trackCacheByPath.value[path] ?? null,
		}))
	);
	const nextSuggestionPath = computed(() => {
		const current = currentPath.value;
		for (let index = history.value.length - 1; index >= 0; index -= 1) {
			const candidate = history.value[index];
			if (candidate && candidate !== current) {
				return candidate;
			}
		}
		return null;
	});
	const hasNextTrack = computed(() => {
		// Repitiendo una, siempre hay algo después: la misma.
		if (settingsStore.repeticion === 'uno' && currentPath.value) {
			return true;
		}
		return queuedCount.value > 0 || Boolean(nextSuggestionPath.value);
	});
	const nextActionLabel = computed(() =>
		queuedCount.value === 0 && nextSuggestionPath.value
			? t('transport.suggested')
			: t('transport.next')
	);
	const isCurrentFavorite = computed(() => {
		if (!currentPath.value) {
			return false;
		}
		return favoritePaths.value.includes(currentPath.value);
	});

	const extractTrackName = (path: string): string => {
		const normalized = path.replace(/\\/g, '/');
		const parts = normalized.split('/');
		return parts[parts.length - 1] || path;
	};

	const syncFavoritesFromStorage = () => {
		if (typeof window === 'undefined') {
			return;
		}

		const raw = window.localStorage.getItem('resonance.favorites');
		if (!raw) {
			favoritePaths.value = [];
			return;
		}

		try {
			const parsed = JSON.parse(raw);
			favoritePaths.value = Array.isArray(parsed)
				? parsed.filter((value): value is string => typeof value === 'string' && value.length > 0)
				: [];
		} catch {
			favoritePaths.value = [];
		}
	};

	const persistFavorites = () => {
		if (typeof window === 'undefined') {
			return;
		}

		window.localStorage.setItem('resonance.favorites', JSON.stringify(favoritePaths.value));
	};

	const syncTrackCacheFromStorage = () => {
		if (typeof window === 'undefined') {
			return;
		}

		const raw = window.localStorage.getItem('resonance.track-cache');
		if (!raw) {
			trackCacheByPath.value = {};
			return;
		}

		try {
			const parsed = JSON.parse(raw) as Record<string, DroppedPlaybackTrack>;
			if (!parsed || typeof parsed !== 'object') {
				trackCacheByPath.value = {};
				return;
			}

			// «Unknown Artist» y «Unknown Album» son los centinelas que escribe el
			// backend, y `lyrics.rs` los reconoce para no salir a buscar la letra
			// de un artista que no existe: acá son dato, no texto de interfaz. La
			// traducción ocurre al mostrarlos, en `useMetadataLabels`.
			const sanitized: Record<string, DroppedPlaybackTrack> = {};
			for (const [path, track] of Object.entries(parsed)) {
				if (!path || !track || typeof track !== 'object') {
					continue;
				}
				sanitized[path] = {
					path,
					title:
						typeof track.title === 'string' && track.title ? track.title : extractTrackName(path),
					artist:
						typeof track.artist === 'string' && track.artist ? track.artist : 'Unknown Artist',
					album: typeof track.album === 'string' && track.album ? track.album : 'Unknown Album',
					// Un caché escrito antes de que estos dos campos existieran
					// no los trae; valen lo mismo que un archivo sin esas
					// etiquetas hasta el próximo barrido.
					album_artist: typeof track.album_artist === 'string' ? track.album_artist : '',
					track_no: typeof track.track_no === 'number' ? track.track_no : 0,
					duration_seconds: typeof track.duration_seconds === 'number' ? track.duration_seconds : 0,
					cover_data_url:
						typeof track.cover_data_url === 'string' || track.cover_data_url === null
							? track.cover_data_url
							: null,
					dominant_color:
						typeof track.dominant_color === 'string' || track.dominant_color === null
							? track.dominant_color
							: null,
				};
			}

			trackCacheByPath.value = sanitized;
		} catch {
			trackCacheByPath.value = {};
		}
	};

	/**
	 * How many tracks keep their metadata between runs.
	 *
	 * Each entry holds a base64 cover, so a handful of them is already
	 * megabytes. localStorage grants about 5 MB per origin, and an unbounded
	 * cache eventually fills it — at which point `setItem` throws and, before
	 * this was handled, took the playback update with it.
	 */
	const TRACK_CACHE_LIMIT = 40;

	const persistTrackCache = () => {
		if (typeof window === 'undefined') {
			return;
		}

		// Oldest entries first, so dropping from the front discards what was
		// added longest ago.
		let entries = Object.entries(trackCacheByPath.value);
		if (entries.length > TRACK_CACHE_LIMIT) {
			entries = entries.slice(-TRACK_CACHE_LIMIT);
			trackCacheByPath.value = Object.fromEntries(entries);
		}

		while (entries.length > 0) {
			try {
				window.localStorage.setItem(
					'resonance.track-cache',
					JSON.stringify(Object.fromEntries(entries.filter(([path]) => !isRemotePath(path))))
				);
				return;
			} catch {
				// Out of quota: halve the cache and try again rather than losing
				// every cover, which would make the player flash blank artwork on
				// each track change.
				entries = entries.slice(Math.ceil(entries.length / 2));
				trackCacheByPath.value = Object.fromEntries(entries);
			}
		}

		try {
			window.localStorage.removeItem('resonance.track-cache');
		} catch {
			// Nothing further to do; the cache is a convenience.
		}
	};

	const persistPlaybackState = async () => {
		try {
			await initPlaybackStorage();
			if (playbackStorage.value) {
				const payload = {
					currentPath: isRemotePath(currentPath.value) ? null : currentPath.value,
					queue: persistableQueuePaths(queueEntries.value),
					positionSeconds: positionSeconds.value,
					isPlaying: isPlaying.value,
					volume: volume.value,
				};
				await playbackStorage.value.set('playback', payload);
				await playbackStorage.value.save();
				return;
			}

			// Fallback to localStorage if plugin-store not available
			if (typeof window !== 'undefined') {
				const payload = {
					currentPath: isRemotePath(currentPath.value) ? null : currentPath.value,
					queue: persistableQueuePaths(queueEntries.value),
					positionSeconds: positionSeconds.value,
					isPlaying: isPlaying.value,
					volume: volume.value,
				};
				try {
					window.localStorage.setItem('resonance.playback-state', JSON.stringify(payload));
				} catch {
					// ignore
				}
			}
		} catch (err) {
			console.error('[persistPlaybackState] failed:', err);
		}
	};

	const syncPlaybackStateFromStorage = async () => {
		try {
			await initPlaybackStorage();
			let parsed: any = null;
			if (playbackStorage.value) {
				parsed = await playbackStorage.value.get('playback');
			} else if (typeof window !== 'undefined') {
				const raw = window.localStorage.getItem('resonance.playback-state');
				if (raw) {
					parsed = JSON.parse(raw);
				}
			}

			if (!parsed) return;

			queueEntries.value = createQueueEntries(
				Array.isArray(parsed.queue)
					? (parsed.queue.filter(
							(p: unknown) => typeof p === 'string' && (p as string).length > 0 && !isRemotePath(p)
						) as string[])
					: []
			);
			void ensureMetadataForPaths(queue.value);

			if (typeof parsed.volume === 'number') {
				volume.value = parsed.volume;
				void setPlaybackVolume(parsed.volume);
			}

			if (parsed.currentPath) {
				await ensureMetadataForPath(parsed.currentPath);
				const restorePos =
					typeof parsed.positionSeconds === 'number' && parsed.positionSeconds > 0
						? parsed.positionSeconds
						: undefined;
				await playDropped(parsed.currentPath, true, restorePos);
				if (!parsed.isPlaying) {
					await pausePlayback();
				}
			}
		} catch (err) {
			console.error('[syncPlaybackStateFromStorage] failed:', err);
		}
	};

	const cacheTrackMetadata = (track: DroppedPlaybackTrack) => {
		if (!track.path) {
			return;
		}

		// Skip identical rewrites. Playback ticks arrive twice a second and used
		// to land here every time, so the whole cache — every cover ever seen,
		// base64-encoded — was re-serialised and written to localStorage 120
		// times a minute, on the main thread, for as long as music played.
		const cached = trackCacheByPath.value[track.path];
		if (cached && sameTrackMetadata(cached, track)) {
			return;
		}

		trackCacheByPath.value = {
			...trackCacheByPath.value,
			[track.path]: track,
		};
		persistTrackCache();
	};

	const sameTrackMetadata = (a: DroppedPlaybackTrack, b: DroppedPlaybackTrack): boolean =>
		a.title === b.title &&
		a.artist === b.artist &&
		a.album === b.album &&
		a.album_artist === b.album_artist &&
		a.track_no === b.track_no &&
		a.duration_seconds === b.duration_seconds &&
		a.cover_data_url === b.cover_data_url &&
		a.dominant_color === b.dominant_color;

	const setCurrentTrackVisuals = (coverDataUrl: string | null, dominantColor: string | null) => {
		if (!currentTrack.value?.path) {
			return;
		}

		currentTrack.value = {
			...currentTrack.value,
			cover_data_url: coverDataUrl,
			dominant_color: dominantColor,
		};

		cacheTrackMetadata(currentTrack.value);
	};

	const getTrackMetadata = (path: string) => {
		return trackCacheByPath.value[path] ?? null;
	};

	const ensureMetadataForPath = async (path: string) => {
		if (!path || trackCacheByPath.value[path]) {
			return trackCacheByPath.value[path] ?? null;
		}

		try {
			const track = await handleDroppedFile(path);
			cacheTrackMetadata(track);
			return track;
		} catch {
			return null;
		}
	};

	const ensureMetadataForPaths = async (paths: string[]) => {
		const uniquePaths = Array.from(
			new Set(paths.filter((path) => path && !trackCacheByPath.value[path]))
		);
		if (uniquePaths.length === 0) {
			return;
		}

		await Promise.allSettled(uniquePaths.map((path) => ensureMetadataForPath(path)));
	};

	const ensureMetadataForFavorites = async () => {
		await ensureMetadataForPaths(favoritePaths.value);
	};

	const showGlobalBadge = (message: string, durationMs = 2600, tone: NoticeTone = 'info') => {
		globalBadgeMessage.value = message;
		globalBadgeTone.value = tone;
		if (typeof window === 'undefined') {
			return;
		}

		if (globalBadgeTimeout !== null) {
			window.clearTimeout(globalBadgeTimeout);
		}

		globalBadgeTimeout = window.setTimeout(() => {
			globalBadgeMessage.value = '';
			globalBadgeTimeout = null;
		}, durationMs);
	};

	/**
	 * El aviso transitorio de la ventana como lista para `ToastArea`, para que
	 * las dos ventanas —la principal y el mini reproductor— lo muestren con la
	 * misma fuente. Antes vivía suelto en `WindowAppLayout`, y el mini
	 * reproductor se quedaba sin él: un corte de red avisado ahí no se veía.
	 */
	const toastNotices = computed<ToastNotice[]>(() =>
		globalBadgeMessage.value
			? [
					{
						id: globalBadgeMessage.value,
						message: globalBadgeMessage.value,
						tone: globalBadgeTone.value,
					},
				]
			: []
	);

	/** Lo que suena, como entrada: conserva la parte remota para re-encolarla. */
	const currentEntry = (): string | QueueEntry | null => {
		if (currentRemote.value && currentPath.value) {
			return { ...createRemoteQueueEntry(currentRemote.value), path: currentPath.value };
		}
		return currentPath.value;
	};

	/** Reproduce una entrada de la cola: remota por el servidor, local por archivo. */
	const playEntry = async (entry: QueueEntry) => {
		if (entry.remote) {
			await playRemote(entry.remote);
			return;
		}
		await playDropped(entry.path);
	};

	const playNextInQueue = async () => {
		if (isAdvancingQueue.value) {
			return;
		}

		// Quién sigue y cómo queda la cola lo decide `elegirSiguiente`, que es
		// donde vive toda la regla de repetir y del aleatorio. Las entradas que
		// quedan conservan su identificador: si hay un menú abierto sobre alguna,
		// sigue hablando de esa canción y no de la que le quedó el lugar.
		const { siguiente, cola } = elegirSiguiente(
			queueEntries.value,
			currentEntry(),
			settingsStore.repeticion,
			settingsStore.aleatorio
		);
		if (!siguiente) {
			return;
		}

		queueEntries.value = cola;
		isAdvancingQueue.value = true;
		try {
			await playEntry(siguiente);
		} catch {
			// Se baja la bandera antes de reintentar: la llamada recursiva tiene su
			// propio guard por `isAdvancingQueue`, así que si siguiera en `true`
			// volvería en el acto sin reproducir nada y la cola se trabaría en la
			// entrada que falló. (Con una pista local el error no llegaba acá
			// —`playDropped` se lo traga—; una remota sí lo propaga.)
			isAdvancingQueue.value = false;
			if (queue.value.length > 0) {
				await playNextInQueue();
			}
		} finally {
			isAdvancingQueue.value = false;
		}
	};

	const playSuggestedTrack = async () => {
		const suggestedPath = nextSuggestionPath.value;
		if (!suggestedPath) {
			return false;
		}

		await playDropped(suggestedPath, false);
		return true;
	};

	const advancePlayback = async () => {
		// Repitiendo una, la cola vacía no es el final: vuelve a sonar la misma.
		if (queue.value.length > 0 || (settingsStore.repeticion === 'uno' && currentPath.value)) {
			await playNextInQueue();
			return;
		}

		await playSuggestedTrack();
	};

	const tryAutoAdvance = (payload: PlaybackProgressEvent) => {
		if (isAdvancingQueue.value) return;
		if (!payload.path || !hasNextTrack.value) return;
		// Una pista remota no avanza por el reloj: su posición es tiempo de pared
		// y un tramo de red lenta cerca del final lo haría llegar a la duración
		// con audio todavía por sonar, saltando a la siguiente mientras ffmpeg
		// aún reconecta. El fin de una remota lo decide el backend (su evento
		// `finished`/`interrupted`, que mira el sink vaciado), no esto.
		if (isRemotePath(payload.path)) return;
		if (lastAutoAdvancedPath.value === payload.path) return;

		const effectiveDuration = payload.duration_seconds ?? durationSeconds.value;
		if (!effectiveDuration || effectiveDuration <= 0) return;
		if (payload.position_seconds < effectiveDuration) return;

		lastAutoAdvancedPath.value = payload.path;
		void advancePlayback();
	};

	/**
	 * The backend saw the track play out.
	 *
	 * This is the authoritative end-of-track signal. Inferring it from the
	 * position reaching the duration only works when the file's tags declare
	 * one; without it, the track ended and the player just sat there — and at
	 * the end of the queue nothing ever cleared the playing state.
	 */
	const handleTrackFinished = (finishedPath: string | null) => {
		if (isAdvancingQueue.value) return;
		if (finishedPath && lastAutoAdvancedPath.value === finishedPath) return;
		lastAutoAdvancedPath.value = finishedPath;

		if (hasNextTrack.value) {
			void advancePlayback();
			return;
		}

		void stopPlayback();
	};

	/**
	 * El backend cortó una pista remota que no llegó al final: se cayó la
	 * conexión con el servidor de música a mitad de la canción.
	 *
	 * El backend ya frenó la pista cortada antes de emitir el aviso, y su
	 * instantánea posterior (con la pista en blanco) limpia el estado del
	 * frontend. Acá sólo se avisa, de forma visible, para que el corte no sea
	 * silencioso; **no** se manda otro `stop`: entre que arranca una pista de
	 * reemplazo y llega su instantánea, `currentPath` todavía apunta a la vieja,
	 * y un `stop` acá frenaría la nueva. Tampoco se avanza la cola: la canción
	 * no terminó.
	 *
	 * Si el aviso llega tarde, cuando `currentPath` ya pasó a otra pista, no se
	 * muestra —como `handleCrossfadeStarted`, que compara contra la cabeza de la
	 * cola antes de tocar nada—.
	 */
	const handleTrackInterrupted = (interruptedPath: string | null) => {
		if (interruptedPath !== null && interruptedPath !== currentPath.value) {
			return;
		}
		showGlobalBadge(t('player.remoteInterrupted'), REMOTE_INTERRUPTED_TOAST_MS, 'warning');
	};

	/**
	 * The backend began overlapping into the next track.
	 *
	 * It already started playing it — there is nothing to launch here. What is
	 * left is the bookkeeping `playDropped` would have done: take the entry off
	 * the queue, record where we came from, and move the displayed track
	 * forward so the cover, the title and Discord change with what is audible
	 * rather than four seconds later.
	 *
	 * The path is checked against the head of the queue before popping. The
	 * backend was told what was next some time ago, and if the queue changed in
	 * between, removing the head blindly would drop a song nobody played.
	 */
	const handleCrossfadeStarted = (metadata: NowPlayingMetadata | null) => {
		if (!metadata?.path) return;

		const [head, ...rest] = queueEntries.value;
		if (head?.path !== metadata.path) {
			return;
		}
		queueEntries.value = rest;

		if (currentPath.value && currentPath.value !== metadata.path && !currentRemote.value) {
			history.value.push(currentPath.value);
		}

		const track = {
			path: metadata.path,
			title: metadata.title,
			artist: metadata.artist,
			album: metadata.album,
			album_artist: metadata.album_artist,
			track_no: metadata.track_no,
			duration_seconds: metadata.duration_seconds,
			cover_data_url: metadata.cover_data_url,
			dominant_color: metadata.dominant_color,
		};
		currentRemote.value = null;
		currentTrack.value = track;
		cacheTrackMetadata(track);
		currentPath.value = metadata.path;
		durationSeconds.value = metadata.duration_seconds;
		// The old track's end is no longer an event worth acting on: it is being
		// faded out, not finished.
		lastAutoAdvancedPath.value = null;
		// Told now rather than waiting for the next progress tick: that tick is
		// up to half a second away, and the point of the event is that everything
		// on show changes when the new track becomes audible.
		avisarADiscord();
	};

	const applyProgress = (payload: PlaybackProgressEvent) => {
		const prevPath = currentPath.value;
		currentPath.value = payload.path;
		const dur = payload.duration_seconds ?? durationSeconds.value;
		positionSeconds.value = dur
			? Math.min(payload.position_seconds, dur)
			: payload.position_seconds;
		if (prevPath !== payload.path) {
			durationSeconds.value = payload.duration_seconds;
		} else if (payload.duration_seconds !== null) {
			durationSeconds.value = payload.duration_seconds;
		}
		isPlaying.value = payload.is_playing;
		isPaused.value = payload.is_paused;
		volume.value = payload.volume;

		if (payload.now_playing) {
			const nowPlaying: NowPlayingMetadata = payload.now_playing;
			const cachedTrack = trackCacheByPath.value[nowPlaying.path] ?? null;
			currentTrack.value = {
				path: nowPlaying.path,
				title: nowPlaying.title,
				artist: nowPlaying.artist,
				album: nowPlaying.album,
				album_artist: nowPlaying.album_artist ?? cachedTrack?.album_artist ?? '',
				track_no: nowPlaying.track_no ?? cachedTrack?.track_no ?? 0,
				duration_seconds: nowPlaying.duration_seconds,
				// Preserve cached/embedded visuals when playback events don't include them.
				cover_data_url: nowPlaying.cover_data_url ?? cachedTrack?.cover_data_url ?? null,
				dominant_color: nowPlaying.dominant_color ?? cachedTrack?.dominant_color ?? null,
			};
			cacheTrackMetadata(currentTrack.value);
		} else if (!payload.path) {
			currentTrack.value = null;
		}

		if (payload.is_playing) {
			lastAutoAdvancedPath.value = null;
		}

		avisarADiscord();

		tryAutoAdvance(payload);
	};

	/** Lo último que se le mandó a Discord, y cuándo. */
	let ultimoAvisoADiscord: { estado: EstadoParaDiscord; momento: number } | null = null;

	/**
	 * La dirección de la tapa, por álbum.
	 *
	 * Se guarda también cuando no se encontró ninguna —cadena vacía—, que es
	 * justamente lo que evita volver a preguntar por el mismo álbum en cada
	 * canción.
	 */
	const tapasRemotas = new Map<string, string>();
	/** La del tema que suena, o `null` mientras no se sepa. */
	let tapaRemotaActual: string | null = null;
	/** De qué álbum es `tapaRemotaActual`. */
	let albumDeLaTapa = '';
	/**
	 * Los álbumes que se están averiguando ahora mismo, para no pedirlos dos
	 * veces.
	 *
	 * Un conjunto y no «el último»: entre que empieza una búsqueda y termina
	 * puede sonar otro álbum y volver el primero —una cola de dos, o alguien
	 * yendo y viniendo—, y con una sola marca la segunda vuelta del primero
	 * arrancaba otra búsqueda idéntica.
	 */
	const albumesEnAveriguacion = new Set<string>();
	/**
	 * Si la presencia está encendida, preguntado una sola vez.
	 *
	 * La respuesta no cambia mientras la aplicación viva: el hilo de Discord
	 * arranca —o no— al abrir, según haya identificador configurado.
	 */
	let presenciaEncendida: Promise<boolean> | null = null;

	const claveDeAlbum = (artista: string, album: string) => `${artista}|${album}`;

	/**
	 * Busca la dirección de la tapa del álbum que suena.
	 *
	 * Sale a la red, así que **sólo se hace si Discord está configurado**: para
	 * la ventana la tapa ya está resuelta por otro lado, y quien no usa la
	 * presencia no tiene por qué mandarle el nombre de cada álbum que escucha a
	 * un servicio ajeno.
	 */
	const averiguarTapaRemota = async (artista: string, album: string, clave: string) => {
		if (albumesEnAveriguacion.has(clave)) {
			return;
		}
		albumesEnAveriguacion.add(clave);

		try {
			presenciaEncendida ??= presenciaActiva();
			if (!(await presenciaEncendida)) {
				return;
			}

			const portada = await fetchAlbumCover(artista, album);
			tapasRemotas.set(clave, portada.remote_url || '');

			// Puede haber cambiado la canción mientras se preguntaba.
			if (albumDeLaTapa === clave && portada.remote_url) {
				tapaRemotaActual = portada.remote_url;
				avisarADiscord();
			}
		} catch {
			// Que no haya tapa no es un problema: la tarjeta sale con el logo
			// del sistema, como salía siempre.
			tapasRemotas.set(clave, '');
		} finally {
			albumesEnAveriguacion.delete(clave);
		}
	};

	/**
	 * La dirección para el tema que suena, si ya se sabe.
	 *
	 * Mira la tabla y, la primera vez de cada álbum, dispara la averiguación sin
	 * esperarla: avisarle a Discord no puede quedar colgado de la red.
	 */
	const tapaParaDiscord = (artista: string, album: string): string | null => {
		if (!artista || !album) {
			return null;
		}

		const clave = claveDeAlbum(artista, album);
		if (clave !== albumDeLaTapa) {
			albumDeLaTapa = clave;
			tapaRemotaActual = tapasRemotas.get(clave) || null;
		}

		if (!tapasRemotas.has(clave)) {
			void averiguarTapaRemota(artista, album, clave);
		}

		return tapaRemotaActual;
	};

	/**
	 * Le cuenta a Discord lo que está sonando.
	 *
	 * Se llama desde el mismo lugar por donde pasa todo el estado del
	 * reproductor, o sea una vez por segundo, pero casi nunca manda nada:
	 * Discord dibuja la barra solo a partir de las marcas de tiempo, así que
	 * sólo hace falta hablarle cuando cambia la canción, cuando se pausa o
	 * reanuda, y cuando alguien salta a otro punto.
	 */
	const avisarADiscord = () => {
		const pista = currentTrack.value;

		if (!pista || !currentPath.value) {
			if (ultimoAvisoADiscord) {
				ultimoAvisoADiscord = null;
				void limpiarPresencia();
			}
			return;
		}

		const estado: EstadoParaDiscord = {
			path: currentPath.value,
			title: pista.title || pista.path.split('/').pop() || '',
			artist: pista.artist,
			// Sólo sirve una dirección que Discord pueda ver desde su lado: una
			// tapa incrustada en el archivo no lo es. La que va acá es la del
			// servidor del que se bajó la portada del álbum; sin ella el backend
			// cae en el logo del sistema.
			albumArtUrl: tapaParaDiscord(pista.artist, pista.album),
			isPaused: isPaused.value || !isPlaying.value,
			positionSeconds: positionSeconds.value,
			durationSeconds: durationSeconds.value ?? 0,
		};

		const ahora = Date.now();
		const segundos = ultimoAvisoADiscord ? (ahora - ultimoAvisoADiscord.momento) / 1000 : 0;

		if (!hayQueAvisar(ultimoAvisoADiscord?.estado ?? null, estado, segundos)) {
			return;
		}

		ultimoAvisoADiscord = { estado, momento: ahora };
		void enviarPresencia(estado);
	};

	const initProgressListener = async () => {
		if (unlistenProgress) {
			return;
		}

		unlistenProgress = await listen<PlaybackProgressEvent>('audio-playback-progress', (event) => {
			applyProgress(event.payload);
		});

		unlistenTrackFinished = await listen<string | null>('audio-track-finished', (event) => {
			handleTrackFinished(event.payload);
		});

		unlistenTrackInterrupted = await listen<string | null>('audio-track-interrupted', (event) => {
			void handleTrackInterrupted(event.payload);
		});

		unlistenCrossfade = await listen<NowPlayingMetadata | null>(
			'audio-crossfade-started',
			(event) => {
				handleCrossfadeStarted(event.payload);
			}
		);
	};

	const syncPlaybackSnapshot = async () => {
		try {
			const snapshot = await getPlaybackSnapshot();
			applyProgress(snapshot);
		} catch {
			// Ignorado: el listener periódico actualizará el estado si falla la lectura inicial.
		}
	};

	const initMprisNextListener = async () => {
		if (unlistenMprisNext) {
			return;
		}

		unlistenMprisNext = await listen('mpris-next-request', () => {
			void advancePlayback();
		});
	};

	const initMprisPreviousListener = async () => {
		if (unlistenMprisPrevious) {
			return;
		}

		unlistenMprisPrevious = await listen('mpris-previous-request', () => {
			void playPreviousTrack();
		});
	};

	const initMprisStopListener = async () => {
		if (unlistenMprisStop) {
			return;
		}

		unlistenMprisStop = await listen('mpris-stop-request', () => {
			void stopPlayback();
		});
	};

	/**
	 * Atiende los modos cambiados desde el panel del escritorio.
	 *
	 * El panel puede tocar repetir y aleatorio por MPRIS, y hasta ahora los dos
	 * eran de sólo lectura con un valor fijo: se dibujaban los botones y no
	 * hacían nada. El cambio entra por acá y sigue el mismo camino que si
	 * hubiera salido de los botones de la ventana, así que queda guardado igual.
	 */
	const initMprisModeListeners = async () => {
		if (unlistenMprisModos.length > 0) {
			return;
		}

		unlistenMprisModos = [
			await listen<string>('mpris-loop-status-request', (event) => {
				void settingsStore.setRepeticion(event.payload as Repeticion);
			}),
			await listen<boolean>('mpris-shuffle-request', (event) => {
				void settingsStore.setAleatorio(Boolean(event.payload));
			}),
		];
	};

	const disposeMprisModeListeners = () => {
		for (const dejarDeEscuchar of unlistenMprisModos) {
			dejarDeEscuchar();
		}
		unlistenMprisModos = [];
	};

	const disposeProgressListener = () => {
		if (unlistenProgress) {
			unlistenProgress();
			unlistenProgress = null;
		}
		if (unlistenTrackFinished) {
			unlistenTrackFinished();
			unlistenTrackFinished = null;
		}
		if (unlistenTrackInterrupted) {
			unlistenTrackInterrupted();
			unlistenTrackInterrupted = null;
		}
		if (unlistenCrossfade) {
			unlistenCrossfade();
			unlistenCrossfade = null;
		}
	};

	const disposeMprisNextListener = () => {
		if (unlistenMprisNext) {
			unlistenMprisNext();
			unlistenMprisNext = null;
		}
	};

	const disposeMprisPreviousListener = () => {
		if (unlistenMprisPrevious) {
			unlistenMprisPrevious();
			unlistenMprisPrevious = null;
		}
	};

	const disposeMprisStopListener = () => {
		if (unlistenMprisStop) {
			unlistenMprisStop();
			unlistenMprisStop = null;
		}
	};

	const play = async (filePath: string) => {
		busy.value = true;
		error.value = '';
		try {
			await playFile(filePath);
			currentPath.value = filePath;
		} catch (playError: unknown) {
			error.value = t('player.playError').replace('{0}', () => String(playError));
		} finally {
			busy.value = false;
		}
	};

	const playDropped = async (filePath: string, recordHistory = true, seekTo_seconds?: number) => {
		devLog('[playDropped] Iniciando reproducción de:', filePath);
		busy.value = true;
		error.value = '';
		try {
			const cached = trackCacheByPath.value[filePath];
			const track = cached ?? (await handleDroppedFile(filePath));
			devLog('[playDropped] Track obtenido:', cached ? '(desde cache)' : track);

			if (!cached) {
				await saveLibraryTrack(track);
				console.log('[playDropped] Track sincronizado en SQLite');
			}

			if (
				recordHistory &&
				currentPath.value &&
				currentPath.value !== track.path &&
				!currentRemote.value
			) {
				history.value.push(currentPath.value);
			}
			currentRemote.value = null;
			currentTrack.value = track;
			cacheTrackMetadata(track);
			currentPath.value = track.path;
			durationSeconds.value = track.duration_seconds;
			devLog('[playDropped] Llamando playFile con:', track.path, seekTo_seconds);
			await playFile(track.path, seekTo_seconds);
			devLog('[playDropped] playFile completado exitosamente');
		} catch (dropError: unknown) {
			console.error('[playDropped] Error:', dropError);
			error.value = t('player.dropError').replace('{0}', () => String(dropError));
		} finally {
			busy.value = false;
		}
	};

	/**
	 * Reproduce una pista de servidor. No toca el historial (sólo guarda rutas
	 * locales) y avisa al backend de que no hay siguiente para mezclar: no se
	 * hace crossfade con una pista remota.
	 */
	const playRemote = async (song: RemoteSong) => {
		busy.value = true;
		error.value = '';
		try {
			currentRemote.value = song;
			await playSubsonicSong(song);
		} catch (remoteError: unknown) {
			currentRemote.value = null;
			// Se propaga: quien llama decide cómo mostrarlo (la vista de servidores
			// lo muestra en su propio aviso; el avance de la cola salta a la siguiente).
			throw remoteError;
		} finally {
			busy.value = false;
		}
	};

	const pause = async () => {
		try {
			error.value = '';
			await pausePlayback();
		} catch (pauseError: unknown) {
			error.value = t('player.pauseError').replace('{0}', () => String(pauseError));
		}
	};

	const resume = async () => {
		try {
			error.value = '';
			await resumePlayback();
		} catch (resumeError: unknown) {
			error.value = t('player.resumeError').replace('{0}', () => String(resumeError));
		}
	};

	const togglePlayPause = async () => {
		if (!hasTrack.value) {
			return;
		}
		if (isPaused.value) {
			await resume();
		} else {
			await pause();
		}
	};

	const seekTo = async (seconds: number) => {
		try {
			error.value = '';
			await seekPlayback(seconds);
		} catch (seekError: unknown) {
			error.value = t('player.seekError').replace('{0}', () => String(seekError));
		}
	};

	const setVolume = async (nextVolume: number) => {
		const normalized = Math.min(2, Math.max(0, nextVolume));
		volume.value = normalized;
		try {
			error.value = '';
			await setPlaybackVolume(normalized);
		} catch (volumeError: unknown) {
			error.value = t('player.volumeError').replace('{0}', () => String(volumeError));
		}
	};

	const stopPlayback = async () => {
		try {
			error.value = '';
			ultimoAvisoADiscord = null;
			void limpiarPresencia();
			await stopPlaybackCommand();
		} catch (stopError: unknown) {
			error.value = t('player.stopError').replace('{0}', () => String(stopError));
		}
	};

	const playPreviousTrack = async () => {
		if (hasTrack.value && positionSeconds.value > 5) {
			await seekTo(0);
			return;
		}

		const previousPath = history.value.pop();
		if (!previousPath) {
			await seekTo(0);
			return;
		}

		await playDropped(previousPath, false);
	};

	const setDragOver = (value: boolean) => {
		isDragOver.value = value;
	};

	const clearQueue = () => {
		queueEntries.value = [];
	};

	const isFavoritePath = (path: string) => {
		return favoritePaths.value.includes(path);
	};

	const toggleFavoritePath = (path: string) => {
		if (!path) {
			return;
		}

		const metadata = getTrackMetadata(path);
		const trackLabel = metadata?.title || extractTrackName(path);

		if (isFavoritePath(path)) {
			favoritePaths.value = favoritePaths.value.filter((entry) => entry !== path);
			showGlobalBadge(t('favorites.removedBadge').replace('{0}', () => trackLabel));
		} else {
			favoritePaths.value = [...favoritePaths.value, path];
			showGlobalBadge(t('favorites.addedBadge').replace('{0}', () => trackLabel));
		}

		persistFavorites();
	};

	const toggleCurrentFavorite = () => {
		if (!currentPath.value) {
			return;
		}

		toggleFavoritePath(currentPath.value);
	};

	/**
	 * Quitar de la cola por identificador y no por posición: entre que se abre
	 * el menú y se elige «quitar», la canción que termina puede haber corrido
	 * toda la lista un lugar hacia arriba.
	 */
	const removeQueueItem = (id: string) => {
		queueEntries.value = removeQueueEntry(queueEntries.value, id);
	};

	/** Reordenar, también por identificador y por el mismo motivo. */
	const moveQueueItem = (fromId: string, toId: string) => {
		queueEntries.value = moveQueueEntry(queueEntries.value, fromId, toId);
	};

	/** La entrada señalada, o nada si ya no está en la cola. */
	const getQueueEntry = (id: string) => findQueueEntry(queueEntries.value, id);

	const handleDroppedPaths = async (paths: string[]) => {
		devLog('[handleDroppedPaths] Paths recibidos:', paths);
		const normalized = Array.from(
			new Set(paths.map((path) => path.trim()).filter((path) => path.length > 0))
		);
		devLog('[handleDroppedPaths] Paths normalizados:', normalized);
		const [firstPath, ...rest] = normalized;
		if (!firstPath) {
			devLog('[handleDroppedPaths] No hay primera ruta para reproducir');
			return;
		}

		queueEntries.value = createQueueEntries(rest);
		void ensureMetadataForPaths(normalized);
		devLog('[handleDroppedPaths] Llamando playDropped con:', firstPath);
		await playDropped(firstPath);
	};

	const setScanning = (value: boolean) => {
		isScanning.value = value;
	};

	const reloadLibraryTracks = async () => {
		try {
			// Limpiar cache local primero para forzar recarga desde cero
			trackCacheByPath.value = {};
			persistTrackCache();

			const tracks = await listLibraryTracks();
			const newCache: Record<string, DroppedPlaybackTrack> = {};

			// Extraer metadatos visuales (cover, color) de todos los tracks en batches
			const batchSize = 20;
			const visualMetadata: {
				path: string;
				cover_data_url: string | null;
				dominant_color: string | null;
			}[] = [];

			for (let i = 0; i < tracks.length; i += batchSize) {
				const batch = tracks.slice(i, i + batchSize);
				const batchResults = await Promise.allSettled(
					batch.map(async (track) => {
						try {
							const fullMetadata = await handleDroppedFile(track.path);
							return {
								path: track.path,
								cover_data_url: fullMetadata.cover_data_url,
								dominant_color: fullMetadata.dominant_color,
							};
						} catch {
							return {
								path: track.path,
								cover_data_url: null,
								dominant_color: null,
							};
						}
					})
				);
				for (const result of batchResults) {
					if (result.status === 'fulfilled') {
						visualMetadata.push(result.value);
					}
				}
			}

			// Crear mapa de metadatos visuales por path
			const visualMap: Record<
				string,
				{ cover_data_url: string | null; dominant_color: string | null }
			> = {};
			for (const item of visualMetadata) {
				visualMap[item.path] = item;
			}

			// Reconstruir cache combinando datos de BD con metadatos visuales
			for (const track of tracks) {
				const newVisuals = visualMap[track.path];

				newCache[track.path] = {
					path: track.path,
					title: track.title,
					artist: track.artist,
					album: track.album,
					album_artist: track.album_artist,
					track_no: track.track_no,
					duration_seconds: track.duration_seconds,
					cover_data_url: newVisuals?.cover_data_url ?? null,
					dominant_color: newVisuals?.dominant_color ?? null,
				};
			}

			trackCacheByPath.value = newCache;
			persistTrackCache();
		} catch (err) {
			console.error('[reloadLibraryTracks] Error loading tracks:', err);
		}
	};

	const enqueuePaths = (paths: string[]) => {
		const normalized = Array.from(
			new Set(paths.map((path) => path.trim()).filter((path) => path.length > 0))
		);

		if (normalized.length === 0) {
			return;
		}

		const existing = new Set(queue.value);
		const nextItems = normalized.filter((path) => !existing.has(path));
		if (nextItems.length === 0) {
			return;
		}

		queueEntries.value = [...queueEntries.value, ...createQueueEntries(nextItems)];
		void ensureMetadataForPaths(nextItems);
	};

	const playAlbum = async (paths: string[]) => {
		const normalized = Array.from(
			new Set(paths.map((path) => path.trim()).filter((path) => path.length > 0))
		);
		const [firstPath, ...restPaths] = normalized;
		if (!firstPath) {
			return;
		}

		const existingAfterAlbum = queueEntries.value.filter(
			(entry) => !restPaths.includes(entry.path)
		);
		queueEntries.value = [...createQueueEntries(restPaths), ...existingAfterAlbum];
		void ensureMetadataForPaths(normalized);
		await playDropped(firstPath);
	};

	/**
	 * Reproduce una lista de pistas de servidor: la primera suena ya y el resto
	 * queda al frente de la cola para que avance sola. Las entradas remotas
	 * viejas se reemplazan; las locales ya encoladas siguen detrás.
	 */
	const playRemoteList = async (songs: RemoteSong[]) => {
		const [first, ...rest] = songs;
		if (!first) {
			return;
		}

		const localEntries = queueEntries.value.filter((entry) => !entry.remote);
		queueEntries.value = [...rest.map(createRemoteQueueEntry), ...localEntries];
		for (const song of songs) {
			cacheRemoteMetadata(song);
		}
		await playRemote(first);
	};

	const cacheRemoteMetadata = (song: RemoteSong) => {
		const path = createRemoteQueueEntry(song).path;
		trackCacheByPath.value = {
			...trackCacheByPath.value,
			[path]: {
				path,
				title: song.title,
				artist: song.artist,
				album: song.album,
				album_artist: song.album_artist,
				track_no: song.track_no,
				duration_seconds: song.duration,
				cover_data_url: null,
				dominant_color: null,
			},
		};
	};

	const advanceQueue = async () => {
		await advancePlayback();
	};

	syncTrackCacheFromStorage();
	syncFavoritesFromStorage();
	void ensureMetadataForFavorites();

	// Restaurar estado de reproducción guardado y persistir cambios
	void syncPlaybackStateFromStorage();

	let persistTimer: ReturnType<typeof setTimeout> | null = null;
	const debouncedPersist = () => {
		if (persistTimer) {
			clearTimeout(persistTimer);
		}
		persistTimer = setTimeout(() => {
			void persistPlaybackState();
			persistTimer = null;
		}, 1000);
	};

	watch(
		[currentPath, queue, isPlaying, volume],
		() => {
			debouncedPersist();
		},
		{ deep: false }
	);

	// The backend needs the next path *before* the current track is within four
	// seconds of its end, so it is pushed on every queue change rather than
	// asked for when the moment arrives.
	//
	// Only real queue entries: the end-of-queue "suggested track" fallback stays
	// on the old end-of-track path. Crossfading into it would leave this store
	// unable to tell whether the head of the queue should be consumed, and
	// replaying something out of history is a surprising thing to blend into.
	watch(
		[queue, currentPath],
		() => {
			// Con una pista remota en juego, o como siguiente, no se pide crossfade:
			// el backend no la puede mezclar y el fin de pista avanza igual.
			const head = queueEntries.value[0];
			const upcoming = head && !head.remote && !currentRemote.value ? head.path : null;
			void setNextTrack(upcoming).catch(() => {
				// A lost hint costs an overlap, never a track.
			});
		},
		{ immediate: true }
	);

	watch(positionSeconds, () => {
		debouncedPersist();
	});

	if (typeof window !== 'undefined') {
		beforeUnloadHandler = () => {
			void persistPlaybackState();
		};
		window.addEventListener('beforeunload', beforeUnloadHandler);
		void (async () => {
			try {
				await listen('tauri://close-requested', () => {
					void persistPlaybackState();
				});
			} catch {
				// ignore if not running under Tauri or listen fails
			}
		})();
	}

	return {
		advanceQueue,
		busy,
		clearQueue,
		currentPath,
		currentTrack,
		durationSeconds,
		error,
		handleDroppedPaths,
		hasTrack,
		hasNextTrack,
		initProgressListener,
		syncPlaybackSnapshot,
		initMprisNextListener,
		initMprisPreviousListener,
		initMprisStopListener,
		initMprisModeListeners,
		disposeMprisModeListeners,
		favoritePaths,
		favoriteEntries,
		globalBadgeMessage,
		toastNotices,
		getTrackMetadata,
		enqueuePaths,
		showGlobalBadge,
		playAlbum,
		playRemoteList,
		isCurrentFavorite,
		isFavoritePath,
		isScanning,
		queue,
		queueEntries,
		queuedCount,
		getQueueEntry,
		nextActionLabel,
		nextSuggestionPath,
		trackCacheList,
		ensureMetadataForFavorites,
		ensureMetadataForPath,
		setCurrentTrackVisuals,
		moveQueueItem,
		removeQueueItem,
		reloadLibraryTracks,
		setScanning,
		isDragOver,
		isPaused,
		isStream,
		isRemote,
		isPlaying,
		pause,
		play,
		playDropped,
		playPreviousTrack,
		positionSeconds,
		progressPercent,
		resume,
		seekTo,
		setDragOver,
		setVolume,
		toggleCurrentFavorite,
		toggleFavoritePath,
		togglePlayPause,
		disposeProgressListener,
		disposeMprisNextListener,
		disposeMprisPreviousListener,
		disposeMprisStopListener,
		stopPlayback,
		volume,
	};
});
