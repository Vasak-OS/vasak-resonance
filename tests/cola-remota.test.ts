import { beforeEach, describe, expect, test } from 'bun:test';
import { createPinia, setActivePinia } from 'pinia';
import type { RemoteSong } from '../src/services/subsonic.service';
import { usePlayerStore } from '../src/stores/player';
import { argumentos, arreglar, contestar, emit, invocaciones, olvidarTodo, romper } from './dobles';

/**
 * La cola con pistas de un servidor mezcladas con archivos locales.
 *
 * Las remotas se reproducen por `subsonic_play_song` y las locales por
 * `handle_dropped_file` + `play_file`; las remotas son efímeras (no van al
 * historial ni a lo que se guarda).
 */

const cancion = (id: string): RemoteSong => ({
	id,
	title: `Título ${id}`,
	artist: 'Artista',
	album: 'Álbum',
	album_artist: 'Artista',
	track_no: 1,
	duration: 100,
});

const pistaLocal = (path: string) => ({
	path,
	title: 'Local',
	artist: 'Artista',
	album: 'Álbum',
	album_artist: 'Artista',
	track_no: 1,
	duration_seconds: 100,
	cover_data_url: null,
	dominant_color: null,
});

/** Los ids de las pistas remotas que se pidieron reproducir, en orden. */
const remotasReproducidas = () =>
	invocaciones
		.map((comando, i) => ({ comando, args: argumentos[i] as { song?: { id: string } } }))
		.filter((llamada) => llamada.comando === 'subsonic_play_song')
		.map((llamada) => llamada.args.song?.id);

/** Los archivos locales que se mandaron a reproducir, en orden. */
const localesAbiertas = () =>
	invocaciones
		.map((comando, i) => ({ comando, args: argumentos[i] as { filePath?: string } }))
		.filter((llamada) => llamada.comando === 'play_file')
		.map((llamada) => llamada.args.filePath);

beforeEach(() => {
	// Sin esto los oyentes de un store anterior siguen vivos y atienden el evento.
	olvidarTodo();
	localStorage.clear();
	invocaciones.length = 0;
	argumentos.length = 0;
	arreglar('subsonic_play_song');
	contestar('handle_dropped_file', pistaLocal('/m/local.mp3'));
	setActivePinia(createPinia());
});

describe('reproducir una lista remota', () => {
	test('la primera suena por el servidor y el resto queda como remotas delante de las locales', async () => {
		const player = usePlayerStore();
		player.enqueuePaths(['/m/local.mp3']);

		await player.playRemoteList([cancion('a'), cancion('b'), cancion('c')]);

		expect(remotasReproducidas()).toEqual(['a']);
		expect(player.queueEntries.map((entry) => entry.path)).toEqual([
			'subsonic:b',
			'subsonic:c',
			'/m/local.mp3',
		]);
		expect(player.queueEntries[0].remote?.id).toBe('b');
		expect(player.queueEntries[2].remote).toBeUndefined();
	});

	test('una lista vacía no hace nada', async () => {
		const player = usePlayerStore();

		await player.playRemoteList([]);

		expect(remotasReproducidas()).toEqual([]);
		expect(player.queueEntries).toEqual([]);
	});

	test('al avanzar, la remota va por el servidor y la local por archivo', async () => {
		const player = usePlayerStore();
		player.enqueuePaths(['/m/local.mp3']);
		await player.playRemoteList([cancion('a'), cancion('b'), cancion('c')]);
		// Encolar pide los metadatos del archivo: eso no es reproducirlo.
		invocaciones.length = 0;
		argumentos.length = 0;

		await player.advanceQueue();
		await player.advanceQueue();
		expect(remotasReproducidas()).toEqual(['b', 'c']);
		expect(localesAbiertas()).toEqual([]);

		await player.advanceQueue();
		expect(localesAbiertas()).toEqual(['/m/local.mp3']);
		expect(remotasReproducidas()).toEqual(['b', 'c']);
	});

	test('si el servidor falla con una remota, salta a la siguiente de la cola', async () => {
		const player = usePlayerStore();
		player.enqueuePaths(['/m/local.mp3']);
		await player.playRemoteList([cancion('a'), cancion('b')]);
		invocaciones.length = 0;
		argumentos.length = 0;
		romper('subsonic_play_song');

		await player.advanceQueue();

		expect(localesAbiertas()).toEqual(['/m/local.mp3']);
		expect(player.queueEntries).toEqual([]);
	});
});

describe('el avance por el reloj', () => {
	const progreso = (path: string) => ({
		path,
		position_seconds: 100,
		duration_seconds: 100,
	});

	test('una pista remota no avanza la cola cuando la posición llega a la duración', async () => {
		const player = usePlayerStore();
		await player.initProgressListener();
		await player.playRemoteList([cancion('a'), cancion('b')]);
		invocaciones.length = 0;
		argumentos.length = 0;

		await emit('audio-playback-progress', progreso('subsonic:srv:a'));

		// El fin de una remota lo decide el backend, no el reloj de pared.
		expect(remotasReproducidas()).toEqual([]);
		expect(player.queueEntries.map((entry) => entry.path)).toEqual(['subsonic:b']);
	});

	test('una pista local sí avanza la cola al llegar a la duración', async () => {
		const player = usePlayerStore();
		await player.initProgressListener();
		await player.playRemoteList([cancion('a'), cancion('b')]);
		invocaciones.length = 0;
		argumentos.length = 0;

		await emit('audio-playback-progress', progreso('/m/local.mp3'));

		expect(remotasReproducidas()).toEqual(['b']);
	});
});

describe('lo efímero de las remotas', () => {
	test('una remota que sonaba no entra al historial', async () => {
		const player = usePlayerStore();
		await player.playRemoteList([cancion('a')]);
		// Lo que haría el evento del backend al empezar la pista remota.
		player.currentPath = 'subsonic:srv:a';

		await player.playDropped('/m/local.mp3');
		invocaciones.length = 0;
		argumentos.length = 0;
		await player.playPreviousTrack();

		// Con el historial limpio «anterior» sólo vuelve al principio; sin el
		// arreglo intentaba abrir la clave `subsonic:` como si fuera un archivo.
		expect(localesAbiertas()).toEqual([]);
	});

	test('lo que se guarda no lleva remotas ni la pista remota que suena', async () => {
		const player = usePlayerStore();
		player.enqueuePaths(['/m/local.mp3']);
		await player.playRemoteList([cancion('a'), cancion('b')]);
		player.currentPath = 'subsonic:srv:a';
		invocaciones.length = 0;
		argumentos.length = 0;

		window.dispatchEvent(new Event('beforeunload'));
		for (let i = 0; i < 20; i++) {
			await Promise.resolve();
		}
		await new Promise((resolver) => setTimeout(resolver, 0));

		const guardados = invocaciones
			.map((comando, i) => ({ comando, args: argumentos[i] }))
			.filter((llamada) => llamada.comando === 'plugin:store|set')
			.map((llamada) => JSON.stringify(llamada.args));
		const locales = localStorage.getItem('resonance.playback-state');
		const todo = [...guardados, locales ?? ''].join('\n');

		expect(todo).toContain('/m/local.mp3');
		expect(todo).not.toContain('subsonic:');
	});
});
