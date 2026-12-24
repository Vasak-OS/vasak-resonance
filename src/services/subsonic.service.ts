import { invoke } from '@tauri-apps/api/core';

/**
 * La fuente de música de un servidor propio (Subsonic / Navidrome).
 *
 * El backend guarda la dirección y el usuario en la base y la contraseña en el
 * llavero; acá sólo se ven los comandos. La contraseña viaja una sola vez, en
 * `connectSubsonic`, y no vuelve a la ventana.
 */

/** Un álbum del servidor. */
export interface RemoteAlbum {
	id: string;
	name: string;
	artist: string;
	song_count: number;
	/** Duración total, en segundos. */
	duration: number;
	year?: number;
	/** Identificador de la portada; no es una dirección que se pueda abrir. */
	cover_art?: string;
}

/** Una pista del servidor. */
export interface RemoteSong {
	id: string;
	title: string;
	artist: string;
	album: string;
	album_artist: string;
	track_no: number;
	/** Duración, en segundos. */
	duration: number;
	cover_art?: string;
}

export interface SearchResults {
	albums: RemoteAlbum[];
	songs: RemoteSong[];
}

/** Lo que dice el servidor de sí mismo tras conectar (claves tal cual del backend). */
export interface ServerInfo {
	type: string;
	serverVersion: string;
}

export interface SubsonicStatus {
	configured: boolean;
	url: string;
	username: string;
}

export interface AlbumWithSongs {
	album: RemoteAlbum;
	songs: RemoteSong[];
}

/** Los órdenes de álbumes que entiende el servidor. */
export type AlbumOrder = 'alphabeticalByName' | 'newest' | 'recent' | 'frequent' | 'random';

export async function getSubsonicStatus(): Promise<SubsonicStatus> {
	return invoke<SubsonicStatus>('subsonic_status');
}

/** Valida y guarda el servidor. Lanza el error del backend (texto) si no entra. */
export async function connectSubsonic(
	url: string,
	username: string,
	password: string
): Promise<ServerInfo> {
	return invoke<ServerInfo>('subsonic_connect', { url, username, password });
}

export async function disconnectSubsonic(): Promise<SubsonicStatus> {
	return invoke<SubsonicStatus>('subsonic_disconnect');
}

/** Una página de 100 álbumes; `offset` pagina. */
export async function getSubsonicAlbums(
	order: AlbumOrder = 'alphabeticalByName',
	offset = 0
): Promise<RemoteAlbum[]> {
	return invoke<RemoteAlbum[]>('subsonic_get_albums', { order, offset });
}

export async function getSubsonicAlbum(id: string): Promise<AlbumWithSongs> {
	return invoke<AlbumWithSongs>('subsonic_get_album', { id });
}

export async function searchSubsonic(query: string): Promise<SearchResults> {
	return invoke<SearchResults>('subsonic_search', { query });
}

/** Reproduce la pista directamente, sin pasar por la cola local. */
export async function playSubsonicSong(song: RemoteSong): Promise<void> {
	await invoke('subsonic_play_song', {
		song: {
			id: song.id,
			title: song.title,
			artist: song.artist,
			album: song.album,
			album_artist: song.album_artist,
			track_no: song.track_no,
			duration_seconds: Math.max(0, Math.round(song.duration)),
		},
	});
}
