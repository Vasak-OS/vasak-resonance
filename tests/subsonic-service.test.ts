import { beforeEach, describe, expect, test } from 'bun:test';
import {
	connectSubsonic,
	disconnectSubsonic,
	getSubsonicAlbum,
	getSubsonicAlbums,
	getSubsonicStatus,
	playSubsonicSong,
	type RemoteSong,
	searchSubsonic,
} from '../src/services/subsonic.service';
import { argumentos, arreglar, contestar, invocaciones, romper } from './dobles';

/**
 * El servicio es el borde entre la ventana y el backend: lo que importa es que
 * cada función llame al comando correcto con los argumentos que el backend
 * espera (nombres en snake_case, la duración en `duration_seconds`).
 */

function ultima() {
	return {
		comando: invocaciones[invocaciones.length - 1],
		args: argumentos[argumentos.length - 1],
	};
}

function pista(extra: Partial<RemoteSong> = {}): RemoteSong {
	return {
		id: 's1',
		title: 'Título',
		artist: 'Artista',
		album: 'Álbum',
		album_artist: 'Artista del álbum',
		track_no: 3,
		duration: 215,
		cover_art: 'c1',
		...extra,
	};
}

beforeEach(() => {
	invocaciones.length = 0;
	argumentos.length = 0;
});

describe('el servicio de la fuente Subsonic', () => {
	test('el estado se pide con subsonic_status y devuelve lo del backend', async () => {
		const estado = { configured: true, url: 'http://nas:4533', username: 'ana' };
		contestar('subsonic_status', estado);
		expect(await getSubsonicStatus()).toEqual(estado);
		expect(ultima().comando).toBe('subsonic_status');
	});

	test('conectar manda url, usuario y contraseña a subsonic_connect', async () => {
		const info = { type: 'navidrome', serverVersion: '0.53' };
		contestar('subsonic_connect', info);
		expect(await connectSubsonic('http://nas:4533', 'ana', 'secreta')).toEqual(info);
		expect(ultima()).toEqual({
			comando: 'subsonic_connect',
			args: { url: 'http://nas:4533', username: 'ana', password: 'secreta' },
		});
	});

	test('si el backend rechaza la conexión, el error llega tal cual', async () => {
		romper('subsonic_connect');
		try {
			await expect(connectSubsonic('x', 'y', 'z')).rejects.toThrow('subsonic_connect');
		} finally {
			arreglar('subsonic_connect');
		}
	});

	test('desconectar llama a subsonic_disconnect sin argumentos', async () => {
		const estado = { configured: false, url: '', username: '' };
		contestar('subsonic_disconnect', estado);
		expect(await disconnectSubsonic()).toEqual(estado);
		expect(ultima()).toEqual({ comando: 'subsonic_disconnect', args: undefined });
	});

	test('los álbumes se piden ordenados por nombre y desde cero por omisión', async () => {
		contestar('subsonic_get_albums', []);
		await getSubsonicAlbums();
		expect(ultima()).toEqual({
			comando: 'subsonic_get_albums',
			args: { order: 'alphabeticalByName', offset: 0 },
		});
	});

	test('los álbumes respetan el orden y la página pedidos', async () => {
		contestar('subsonic_get_albums', [{ id: 'a' }]);
		expect(await getSubsonicAlbums('newest', 200)).toEqual([{ id: 'a' }] as never);
		expect(ultima().args).toEqual({ order: 'newest', offset: 200 });
	});

	test('un álbum se pide por id con subsonic_get_album', async () => {
		const respuesta = { album: { id: 'a1' }, songs: [] };
		contestar('subsonic_get_album', respuesta);
		expect(await getSubsonicAlbum('a1')).toEqual(respuesta as never);
		expect(ultima()).toEqual({ comando: 'subsonic_get_album', args: { id: 'a1' } });
	});

	test('la búsqueda manda el texto a subsonic_search', async () => {
		const resultados = { albums: [], songs: [] };
		contestar('subsonic_search', resultados);
		expect(await searchSubsonic('bowie')).toEqual(resultados);
		expect(ultima()).toEqual({ comando: 'subsonic_search', args: { query: 'bowie' } });
	});

	test('reproducir manda la duración como duration_seconds y no filtra la portada', async () => {
		await playSubsonicSong(pista());
		expect(ultima()).toEqual({
			comando: 'subsonic_play_song',
			args: {
				song: {
					id: 's1',
					title: 'Título',
					artist: 'Artista',
					album: 'Álbum',
					album_artist: 'Artista del álbum',
					track_no: 3,
					duration_seconds: 215,
				},
			},
		});
	});

	test('la duración con decimales se redondea a segundos enteros', async () => {
		await playSubsonicSong(pista({ duration: 215.6 }));
		const { song } = ultima().args as { song: { duration_seconds: number } };
		expect(song.duration_seconds).toBe(216);
	});

	test('una duración negativa se manda como cero', async () => {
		await playSubsonicSong(pista({ duration: -5 }));
		const { song } = ultima().args as { song: { duration_seconds: number } };
		expect(song.duration_seconds).toBe(0);
	});
});
