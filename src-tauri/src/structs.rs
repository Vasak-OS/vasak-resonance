use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub id: Option<i64>,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// El artista **del álbum**, que puede no ser el del tema.
    ///
    /// Es la etiqueta que existe para las recopilaciones: cada pista tiene su
    /// intérprete y todas comparten el disco. Sin ella, agrupar por artista y
    /// álbum parte una recopilación en un álbum por intérprete.
    ///
    /// Vacío cuando el archivo no la trae, que es lo normal en un disco de un
    /// solo artista; ahí el del tema alcanza.
    pub album_artist: String,
    /// El número de pista dentro del álbum, o 0 si el archivo no lo dice.
    pub track_no: i64,
    pub duration_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryTrack {
    pub id: i64,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Ver [`Track::album_artist`].
    pub album_artist: String,
    /// Ver [`Track::track_no`].
    pub track_no: i64,
    pub duration_seconds: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanSummary {
    pub scanned_files: usize,
    /// Temas que no estaban en la biblioteca.
    pub inserted_tracks: usize,
    /// Temas que ya estaban y cuyo archivo cambió desde la última vez.
    pub updated_tracks: usize,
    /// Temas que ya estaban y cuyo archivo no cambió: no se abrieron siquiera.
    pub unchanged_tracks: usize,
    /// Temas que estaban en la biblioteca y ya no en el disco.
    pub removed_tracks: usize,
    pub skipped_non_audio: usize,
    pub failed_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DroppedPlaybackTrack {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Ver [`Track::album_artist`].
    pub album_artist: String,
    /// Ver [`Track::track_no`].
    pub track_no: i64,
    pub duration_seconds: i64,
    pub cover_data_url: Option<String>,
    pub dominant_color: Option<String>,
}

/// Una pista remota lista para reproducir: la dirección de stream que arma el
/// backend —con el token de autenticación, por eso no viene de la ventana— más
/// los metadatos que la ventana ya conoce de haber navegado la biblioteca.
///
/// A diferencia de un archivo local, acá no hay nada que abrir con `lofty`: el
/// título, el artista y la duración los trae el servidor, así que viajan en el
/// mismo pedido en vez de leerse de los bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemotePlayback {
    /// La dirección de stream **firmada** —lleva el token de autenticación—, sólo
    /// para el argumento de ffmpeg. No sale de `audio_manager`: no se publica en
    /// el «suena ahora», ni en MPRIS, ni en el evento de progreso. Ver
    /// [`RemotePlayback::public_id`].
    pub url: String,
    /// La identidad **sin secreto** de la pista (p. ej. `subsonic:<id>`), que es
    /// lo único que viaja a la ventana y al bus como `path`/`xesam:url`.
    ///
    /// Separada de `url` a propósito: si la URL firmada se usara como `path`
    /// —como se hace con la radio, cuya dirección es pública— el token
    /// `md5(contraseña + sal)` y la sal en claro quedarían a la vista de
    /// cualquier proceso de la sesión (la ventana, MPRIS), que podría sacar la
    /// contraseña del servidor por fuerza bruta. Ese era el agujero que la
    /// revisión de seguridad encontró.
    pub public_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Ver [`Track::album_artist`].
    pub album_artist: String,
    /// Ver [`Track::track_no`].
    pub track_no: i64,
    pub duration_seconds: u64,
    pub cover_data_url: Option<String>,
    pub dominant_color: Option<String>,
}

impl RemotePlayback {
    /// El «suena ahora» de esta pista, **sin la URL firmada**.
    ///
    /// El `path` sale de `public_id`, nunca de `url`: es el invariante que cierra
    /// la fuga que encontró la revisión de seguridad —`path` se publica en el
    /// evento de progreso y en MPRIS—. Que esté acá, y no inline en el hilo de
    /// audio, es para poder probarlo sin montar el reproductor.
    pub fn now_playing(&self) -> NowPlayingMetadata {
        NowPlayingMetadata {
            path: self.public_id.clone(),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            album_artist: self.album_artist.clone(),
            track_no: self.track_no,
            duration_seconds: self.duration_seconds,
            cover_data_url: self.cover_data_url.clone(),
            dominant_color: self.dominant_color.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NowPlayingMetadata {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Ver [`Track::album_artist`].
    pub album_artist: String,
    /// Ver [`Track::track_no`].
    pub track_no: i64,
    pub duration_seconds: u64,
    pub cover_data_url: Option<String>,
    pub dominant_color: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlaybackProgressEvent {
    pub path: Option<String>,
    pub position_seconds: u64,
    pub duration_seconds: Option<u64>,
    pub is_playing: bool,
    pub is_paused: bool,
    pub volume: f32,
    /// Behind an `Arc` because this snapshot is cloned twice per tick — once
    /// into the shared state and once into the emitted event — and
    /// `cover_data_url` is a base64 image, routinely hundreds of kilobytes. As
    /// a plain field that was a megabyte or so of memcpy and allocator churn
    /// every second, for a value that only changes when the track does.
    /// Serialisation is unaffected: serde sees straight through an `Arc`.
    pub now_playing: Option<Arc<NowPlayingMetadata>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LyricsLine {
    pub time_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackLyricsPayload {
    pub source: String,
    pub synced: bool,
    pub instrumental: bool,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
    pub lines: Vec<LyricsLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistTrack {
    pub playlist_id: i64,
    pub track_id: i64,
    pub position: i64,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_seconds: i64,
}

#[cfg(test)]
mod pruebas {
    use super::*;

    const URL_FIRMADA: &str =
        "http://nas.local/rest/stream.view?u=yo&t=deadbeefdeadbeefdeadbeefdeadbeef&s=abc123&id=42";

    fn pista_remota() -> RemotePlayback {
        RemotePlayback {
            url: URL_FIRMADA.to_string(),
            public_id: "subsonic:42".to_string(),
            title: "Jijiji".to_string(),
            artist: "Los Redondos".to_string(),
            album: "Luzbelito".to_string(),
            album_artist: "Patricio Rey".to_string(),
            track_no: 4,
            duration_seconds: 240,
            cover_data_url: Some("data:image/png;base64,AAAA".to_string()),
            dominant_color: Some("#112233".to_string()),
        }
    }

    /// Regresión de seguridad: el `path` del «suena ahora» se publica a la
    /// ventana y a MPRIS. Si saliera de la URL firmada, el token
    /// `md5(contraseña + sal)` y la sal quedarían a la vista de cualquier
    /// proceso de la sesión, que podría sacar la contraseña por fuerza bruta.
    #[test]
    fn el_suena_ahora_publica_la_identidad_sin_secreto() {
        let pista = pista_remota();
        let path = pista.now_playing().path;

        assert_eq!(path, pista.public_id);
        assert_eq!(path, "subsonic:42");
    }

    #[test]
    fn el_suena_ahora_no_filtra_la_url_firmada_ni_sus_marcas() {
        let pista = pista_remota();
        let publicado = pista.now_playing();

        assert_ne!(publicado.path, pista.url);
        for marca in ["t=", "s=", "deadbeef", "abc123", "stream.view", "http"] {
            assert!(
                !publicado.path.contains(marca),
                "el path publicado filtra {marca:?}: {}",
                publicado.path
            );
        }

        // Tampoco aparece en nada de lo que se serializa hacia la ventana.
        let json = serde_json::to_string(&publicado).unwrap();
        assert!(!json.contains("deadbeef"), "{json}");
        assert!(!json.contains("abc123"), "{json}");
    }

    #[test]
    fn el_suena_ahora_copia_el_resto_de_los_campos_tal_cual() {
        let pista = pista_remota();
        let publicado = pista.now_playing();

        assert_eq!(publicado.title, "Jijiji");
        assert_eq!(publicado.artist, "Los Redondos");
        assert_eq!(publicado.album, "Luzbelito");
        assert_eq!(publicado.album_artist, "Patricio Rey");
        assert_eq!(publicado.track_no, 4);
        assert_eq!(publicado.duration_seconds, 240);
        assert_eq!(
            publicado.cover_data_url.as_deref(),
            Some("data:image/png;base64,AAAA")
        );
        assert_eq!(publicado.dominant_color.as_deref(), Some("#112233"));
    }
}
