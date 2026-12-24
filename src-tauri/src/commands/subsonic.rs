//! La fuente de música de un servidor propio, desde la ventana.
//!
//! Todo lo de acá toca la red, el llavero o la base —las tres cosas
//! bloquean—, así que cada comando trabaja en un hilo aparte con
//! [`en_otro_hilo`], igual que Last.fm: bloquear el hilo de la interfaz dejaría
//! la ventana congelada esperando al servidor.
//!
//! La contraseña entra **una sola vez**, en [`subsonic_connect`], desde el
//! formulario de la propia aplicación. De ahí va al llavero y no vuelve a salir
//! a la ventana: para navegar, buscar y reproducir, el backend la saca del
//! llavero cuando la necesita. La dirección de stream, que lleva el token, se
//! arma acá y se le pasa al reproductor; nunca cruza a la página.

use tauri::State;

use crate::audio_manager::AudioState;
use crate::structs::RemotePlayback;
use crate::subsonic::{Connection, RemoteAlbum, RemoteSong, SearchResults, ServerInfo};
use crate::subsonic_store::{self, SubsonicStatus};

/// El álbum y sus pistas, para la ventana.
#[derive(serde::Serialize)]
pub struct AlbumWithSongs {
    pub album: RemoteAlbum,
    pub songs: Vec<RemoteSong>,
}

/// Lo que la ventana manda para reproducir una pista: el identificador —con el
/// que el backend arma la dirección de stream— y los metadatos que ya tiene de
/// haber navegado la biblioteca, para que el «suena ahora» no espere a nada.
#[derive(serde::Deserialize)]
pub struct PlayRequest {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub album_artist: String,
    #[serde(default)]
    pub track_no: i64,
    #[serde(default)]
    pub duration_seconds: u64,
}

/// Si hay un servidor configurado, y cuál.
#[tauri::command]
pub async fn subsonic_status() -> SubsonicStatus {
    en_otro_hilo(subsonic_store::status)
        .await
        .unwrap_or(SubsonicStatus {
            configured: false,
            url: String::new(),
            username: String::new(),
        })
}

/// Conecta con un servidor: valida la dirección, comprueba las credenciales con
/// un `ping` y, si sirven, las guarda —dirección y usuario en la base, la
/// contraseña en el llavero—.
///
/// No se guarda nada si el `ping` falla: así no queda configurado un servidor
/// que no entra, con una contraseña en el llavero que no abre nada.
#[tauri::command]
pub async fn subsonic_connect(
    url: String,
    username: String,
    password: String,
) -> Result<ServerInfo, String> {
    en_otro_hilo(move || {
        let conn = Connection::new(&url, &username)?;
        // La contraseña se envuelve para que se borre de la memoria al terminar,
        // pase lo que pase en el medio.
        let secreto = zeroize::Zeroizing::new(password);

        let cliente = crate::subsonic::SubsonicClient::new(conn.clone(), secreto.clone())?;
        let info = cliente.ping()?;

        subsonic_store::save_connection(&conn, &secreto)?;
        Ok(info)
    })
    .await?
}

/// Olvida el servidor configurado.
#[tauri::command]
pub async fn subsonic_disconnect() -> Result<SubsonicStatus, String> {
    en_otro_hilo(|| {
        subsonic_store::forget()?;
        Ok(subsonic_store::status())
    })
    .await?
}

/// Lista álbumes del servidor. `order` es el orden de Subsonic
/// (`alphabeticalByName` por omisión); `offset` pagina.
#[tauri::command]
pub async fn subsonic_get_albums(
    order: Option<String>,
    offset: Option<u32>,
) -> Result<Vec<RemoteAlbum>, String> {
    en_otro_hilo(move || {
        let cliente = cliente_conectado()?;
        let orden = order.unwrap_or_else(|| "alphabeticalByName".to_string());
        cliente.album_list(&orden, offset.unwrap_or(0))
    })
    .await?
}

/// Un álbum con sus pistas.
#[tauri::command]
pub async fn subsonic_get_album(id: String) -> Result<AlbumWithSongs, String> {
    en_otro_hilo(move || {
        let cliente = cliente_conectado()?;
        let (album, songs) = cliente.album(&id)?;
        Ok(AlbumWithSongs { album, songs })
    })
    .await?
}

/// Busca álbumes y pistas por texto.
#[tauri::command]
pub async fn subsonic_search(query: String) -> Result<SearchResults, String> {
    en_otro_hilo(move || {
        let cliente = cliente_conectado()?;
        cliente.search(&query)
    })
    .await?
}

/// Reproduce una pista remota: arma la dirección de stream firmada y se la pasa
/// al hilo de audio con los metadatos que la ventana ya tenía.
#[tauri::command]
pub async fn subsonic_play_song(
    audio_state: State<'_, AudioState>,
    song: PlayRequest,
) -> Result<(), String> {
    let audio = audio_state.inner().clone();
    en_otro_hilo(move || {
        let cliente = cliente_conectado()?;
        let url = cliente.stream_url(&song.id)?;
        audio.play_remote(RemotePlayback {
            url,
            // Identidad sin secreto para la ventana y el bus; la URL firmada
            // (con el token) se queda en el campo `url`, que no se publica. Lleva
            // la dirección del servidor para que dos pistas con el mismo id en
            // servidores distintos no compartan identidad (si no, al cambiar de
            // servidor el «suena ahora» de una se confundiría con el de la otra).
            public_id: format!("subsonic:{}:{}", cliente.fuente_id(), song.id),
            title: song.title,
            artist: song.artist,
            album: song.album,
            album_artist: song.album_artist,
            track_no: song.track_no,
            duration_seconds: song.duration_seconds,
            cover_data_url: None,
            dominant_color: None,
        })
    })
    .await?
}

/// El cliente del servidor guardado, o un error si no hay ninguno configurado.
fn cliente_conectado() -> Result<crate::subsonic::SubsonicClient, String> {
    subsonic_store::connected_client()?
        .ok_or_else(|| "No hay ningún servidor de música configurado.".to_string())
}

/// Corre algo que bloquea, fuera del hilo de la interfaz. Igual que en Last.fm.
async fn en_otro_hilo<T, F>(trabajo: F) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tauri::async_runtime::spawn_blocking(trabajo)
        .await
        .map_err(|error| format!("No se pudo hacer el trabajo en otro hilo: {error}"))
}
