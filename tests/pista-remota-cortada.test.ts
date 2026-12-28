import { beforeEach, describe, expect, test } from 'bun:test';
import { createPinia, setActivePinia } from 'pinia';
import type { RemoteSong } from '../src/services/subsonic.service';
import { usePlayerStore } from '../src/stores/player';
import { argumentos, arreglar, emit, invocaciones, olvidarTodo } from './dobles';

/**
 * Una pista remota que se corta por la red.
 *
 * El backend avisa con `audio-track-interrupted`; el reproductor se detiene y
 * lo dice, en vez de saltar a la siguiente como si la canción hubiera terminado.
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

const remotasReproducidas = () =>
	invocaciones
		.map((comando, i) => ({ comando, args: argumentos[i] as { song?: { id: string } } }))
		.filter((llamada) => llamada.comando === 'subsonic_play_song')
		.map((llamada) => llamada.args.song?.id);

beforeEach(() => {
	olvidarTodo();
	localStorage.clear();
	invocaciones.length = 0;
	argumentos.length = 0;
	arreglar('subsonic_play_song');
	setActivePinia(createPinia());
});

describe('el corte de red en una pista remota', () => {
	test('avisa sin frenar ni avanzar la cola', async () => {
		const player = usePlayerStore();
		await player.initProgressListener();
		await player.playRemoteList([cancion('a'), cancion('b')]);
		player.currentPath = 'subsonic:srv:a';
		invocaciones.length = 0;
		argumentos.length = 0;

		await emit('audio-track-interrupted', 'subsonic:srv:a');

		// Frenar la pista cortada es cosa del backend, que ya lo hizo al avisar.
		expect(invocaciones).not.toContain('stop');
		// El aviso es visible (toast), no sólo un texto interno que nadie dibuja.
		expect(player.toastNotices).toEqual([
			expect.objectContaining({ message: 'player.remoteInterrupted', tone: 'warning' }),
		]);
		expect(player.error).toBe('');
		// La siguiente sigue en la cola y no se mandó a reproducir.
		expect(player.queueEntries.map((entry) => entry.path)).toEqual(['subsonic:b']);
		expect(remotasReproducidas()).toEqual([]);
	});
});

describe('un aviso de corte de otra pista', () => {
	test('no frena la pista que suena ahora ni muestra el aviso', async () => {
		const player = usePlayerStore();
		await player.initProgressListener();
		await player.playRemoteList([cancion('a'), cancion('b')]);
		player.currentPath = 'subsonic:srv:b';
		invocaciones.length = 0;
		argumentos.length = 0;

		// Llega tarde: el corte era de la `a` y ya se saltó a la `b`.
		await emit('audio-track-interrupted', 'subsonic:srv:a');

		expect(invocaciones).not.toContain('stop');
		expect(player.toastNotices).toEqual([]);
	});

	test('sin ruta en el aviso se asume la pista actual: avisa', async () => {
		const player = usePlayerStore();
		await player.initProgressListener();
		await player.playRemoteList([cancion('a')]);
		player.currentPath = 'subsonic:srv:a';
		invocaciones.length = 0;

		await emit('audio-track-interrupted', null);

		expect(invocaciones).not.toContain('stop');
		expect(player.toastNotices).toHaveLength(1);
	});

	test('no frena una pista de reemplazo que ya arrancó aunque currentPath siga en la cortada', async () => {
		const player = usePlayerStore();
		await player.initProgressListener();
		await player.playRemoteList([cancion('a'), cancion('b')]);
		player.currentPath = 'subsonic:srv:a';
		// Arranca el reemplazo: `currentPath` sigue en la `a` hasta que llegue la
		// instantánea del backend (ventana de lag).
		invocaciones.length = 0;
		argumentos.length = 0;
		await player.advanceQueue();
		expect(remotasReproducidas()).toEqual(['b']);
		invocaciones.length = 0;
		argumentos.length = 0;

		await emit('audio-track-interrupted', 'subsonic:srv:a');

		// Un `stop` acá frenaría la `b` recién arrancada.
		expect(invocaciones).not.toContain('stop');
		expect(player.toastNotices).toHaveLength(1);
	});
});

describe('isRemote', () => {
	test('es verdadero para una ruta de servidor', () => {
		const player = usePlayerStore();
		player.currentPath = 'subsonic:srv:a';

		expect(player.isRemote).toBe(true);
	});

	test('es falso para un archivo local y sin pista', () => {
		const player = usePlayerStore();

		expect(player.isRemote).toBe(false);
		player.currentPath = '/m/local.mp3';
		expect(player.isRemote).toBe(false);
	});
});
