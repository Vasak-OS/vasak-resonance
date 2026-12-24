//! La fuente de música on-demand: un servidor **Subsonic** propio.
//!
//! Subsonic es un protocolo abierto que hablan Navidrome, Airsonic y el modo
//! Subsonic de Jellyfin, entre otros. En vez de depender de una instancia ajena
//! —como hace la radio con Radio Browser— acá la persona apunta a **su** propio
//! servidor: la biblioteca, la ley y la disponibilidad son suyas.
//!
//! Tres cosas separan este archivo en dos mitades, y la división es a propósito.
//!
//! **La contraseña no viaja nunca.** La autenticación de Subsonic firma cada
//! petición con `token = md5(contraseña + sal)` y una `sal` nueva por petición:
//! lo que va por el cable es el token, que sirve una sola vez, no la contraseña.
//! La contraseña vive en el llavero del sistema ([`load_password`]) y se borra
//! de la memoria en cuanto se usó (`Zeroizing`). No se guarda en la base ni en
//! la configuración, y **no cruza a la ventana**: la dirección de stream, que
//! lleva el token, la arma el backend y se la pasa al reproductor; la ventana
//! sólo conoce el identificador de la pista.
//!
//! **Lo que devuelve el servidor lo escribió el servidor.** Un nombre de álbum,
//! un título, un identificador: todo termina en una lista de la ventana. Igual
//! que con la radio, se limpia —sin caracteres de control, con un techo de
//! largo— antes de salir de acá.
//!
//! **La construcción de la petición y el parseo de la respuesta son puros.**
//! Arman y leen texto, no tocan la red, y es lo que se prueba con respuestas de
//! ejemplo. El I/O —`reqwest` bloqueante— es la otra mitad, [`SubsonicClient`],
//! y es fina a propósito: pide, comprueba el estado HTTP, y le pasa el cuerpo a
//! las funciones puras.

use std::io::Read;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::lastfm::a_hexadecimal;

/// La versión del protocolo que decimos hablar.
///
/// 1.16.1 es la última de la especificación de referencia y la que aceptan
/// Navidrome, Airsonic y el modo Subsonic de Jellyfin. Pedir una más nueva hace
/// que un servidor viejo conteste con el error 30 («el servidor no la soporta»).
const API_VERSION: &str = "1.16.1";

/// Con qué nombre nos presentamos. Subsonic lo pide (`c`) y algunos servidores
/// lo muestran en su panel de sesiones.
const CLIENT_NAME: &str = "vasak-resonance";

/// Cuánto se espera a la red antes de darlo por perdido.
const TIMEOUT: Duration = Duration::from_secs(15);

/// Hasta cuántos bytes se leen de una respuesta antes de cortar.
///
/// El servidor es propio, pero por `http` en la LAN puede haber un intermediario
/// —o el servidor mismo estar comprometido— y una respuesta sin fin agotaría la
/// memoria. Una lista de álbumes o un álbum son de kilobytes; 32 MiB es
/// holgadísimo y a la vez un techo. Pasado el techo, el cuerpo queda cortado y el
/// parseo falla, que es el resultado correcto para una respuesta abusiva.
const MAX_RESPUESTA: u64 = 32 * 1024 * 1024;

/// Cuántos bytes aleatorios tiene la sal. La especificación sólo pide que sea
/// impredecible; dieciséis bytes —treinta y dos hex— es de sobra.
const SALT_BYTES: usize = 16;

/// Hasta dónde se leen los textos que vienen del servidor (nombres, títulos).
const MAX_TEXTO: usize = 400;

/// Hasta dónde puede medir un identificador. Los de Subsonic son cortos; esto es
/// un techo contra un servidor que devuelve cualquier cosa.
const MAX_ID: usize = 256;

/// Cuántos álbumes se piden de una. El servidor puede tener miles y la vista no
/// los necesita todos; se pagina con `offset`.
pub const TAMANO_PAGINA: u32 = 100;

// ───────────────────────────── Tipos hacia la ventana ─────────────────────────

/// Lo que se sabe del servidor tras un `ping` exitoso.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerInfo {
    /// Qué implementación es (`navidrome`, `airsonic`, …), si la declara.
    #[serde(rename = "type", default)]
    pub tipo: String,
    /// La versión del servidor, si la declara.
    #[serde(rename = "serverVersion", default)]
    pub server_version: String,
}

/// Un álbum, tal como lo lista el servidor.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteAlbum {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub artist: String,
    // `rename(deserialize)` y no a secas: se **lee** `songCount` como lo manda
    // Subsonic, pero se **serializa** `song_count` hacia la ventana, en el mismo
    // snake_case que el resto de la aplicación (ver `Track`). Es el patrón de
    // `radio.rs` con `stationuuid`/`uuid`, y por el mismo motivo.
    #[serde(rename(deserialize = "songCount"), default)]
    pub song_count: u32,
    /// Duración total del álbum, en segundos.
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub year: Option<u32>,
    /// El identificador de la portada, para pedírsela al servidor. No es una
    /// dirección: se le pasa a `getCoverArt`.
    #[serde(rename(deserialize = "coverArt"), default)]
    pub cover_art: Option<String>,
}

/// Una pista, tal como la lista el servidor.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteSong {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    /// El artista del álbum, que puede no ser el de la pista (recopilaciones).
    /// Muchos servidores no lo mandan en la pista; ahí queda vacío.
    ///
    /// Se lee `albumArtist` y se serializa `album_artist`: ver [`RemoteAlbum`].
    #[serde(rename(deserialize = "albumArtist"), default)]
    pub album_artist: String,
    /// El número de pista dentro del álbum, o 0 si no lo dice. Se lee `track` y
    /// se serializa `track_no`, como el `track_no` de la biblioteca local.
    #[serde(rename(deserialize = "track"), default)]
    pub track_no: i64,
    /// Duración de la pista, en segundos.
    #[serde(default)]
    pub duration: i64,
    #[serde(rename(deserialize = "coverArt"), default)]
    pub cover_art: Option<String>,
}

/// Lo que devuelve una búsqueda: álbumes y pistas que coinciden.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SearchResults {
    pub albums: Vec<RemoteAlbum>,
    pub songs: Vec<RemoteSong>,
}

/// El servidor configurado: dirección base validada y usuario.
///
/// La contraseña **no** está acá: vive en el llavero y se pide aparte, para que
/// una `Connection` se pueda clonar, loguear y serializar sin arrastrar el
/// secreto.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Connection {
    /// Normalizada: con esquema `http`/`https`, sin barra final.
    pub base_url: String,
    pub username: String,
}

impl Connection {
    /// Valida y normaliza una dirección de servidor y un usuario.
    ///
    /// La dirección tiene que ser `http(s)` y tener host —se descarta `file:`,
    /// `javascript:`, una ruta suelta—; a diferencia de la radio **sí** se
    /// aceptan hosts de una sola etiqueta (`localhost`, el nombre de una máquina
    /// de la red), porque el servidor propio suele estar justo ahí. Se le saca
    /// la barra final para que al pegar `/rest/...` no queden dos.
    pub fn new(base_url: &str, username: &str) -> Result<Self, String> {
        let base_url = normalizar_base(base_url)?;
        let username = username.trim();
        if username.is_empty() {
            return Err("Falta el nombre de usuario.".to_string());
        }
        if username.chars().any(char::is_control) {
            return Err("El nombre de usuario tiene caracteres que no van.".to_string());
        }
        Ok(Self {
            base_url,
            username: username.to_string(),
        })
    }
}

/// Deja una dirección de servidor lista para pegarle rutas, o la rechaza.
pub fn normalizar_base(base_url: &str) -> Result<String, String> {
    let recortada = base_url.trim();
    if recortada.is_empty() {
        return Err("Falta la dirección del servidor.".to_string());
    }

    let parseada = reqwest::Url::parse(recortada)
        .map_err(|_| "La dirección del servidor no es válida.".to_string())?;

    if !matches!(parseada.scheme(), "http" | "https") {
        return Err("La dirección tiene que empezar con http:// o https://.".to_string());
    }
    if parseada.host_str().is_none_or(str::is_empty) {
        return Err("La dirección del servidor no tiene host.".to_string());
    }
    // Sin usuario ni contraseña embebidos en la dirección (`http://user:pass@…`):
    // `save_connection` guardaría esa dirección tal cual en la base y `status` se
    // la devolvería a la ventana, saltándose la regla de que el secreto sólo vive
    // en el llavero. El usuario va por su campo; la contraseña, por el llavero.
    if !parseada.username().is_empty() || parseada.password().is_some() {
        return Err(
            "La dirección no puede llevar usuario ni contraseña; el usuario va en su campo \
             y la contraseña se guarda aparte."
                .to_string(),
        );
    }
    // Ni consulta ni fragmento (`?…`, `#…`): la base se devuelve tal cual y se le
    // pega `/rest/<endpoint>.view?…`, así que un `?` en la base rompería la ruta.
    // Además la base entra en el `public_id` que ve la ventana y MPRIS, y no tiene
    // por qué cargar nada de eso.
    if parseada.query().is_some() || parseada.fragment().is_some() {
        return Err("La dirección no puede llevar parámetros (`?`) ni ancla (`#`).".to_string());
    }

    Ok(recortada.trim_end_matches('/').to_string())
}

// ───────────────────────────── Autenticación (pura) ───────────────────────────

/// Una sal nueva: [`SALT_BYTES`] bytes del CSPRNG del sistema, en hexadecimal.
///
/// Que sea impredecible es lo único que importa: con una sal fija, dos personas
/// con la misma contraseña firmarían igual, y un token capturado se podría
/// reusar. Si el sistema no da entropía —algo muy raro— se devuelve el error en
/// vez de una sal débil: una firma mala falla en el servidor, que es mejor que
/// una firma predecible que pasa.
pub fn generar_sal() -> Result<String, String> {
    let mut bytes = [0u8; SALT_BYTES];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("No se pudo generar la sal de autenticación: {error}"))?;
    Ok(a_hexadecimal(&bytes))
}

/// El token de Subsonic: `md5(contraseña + sal)` en hexadecimal.
pub fn token(password: &str, salt: &str) -> String {
    use md5::{Digest, Md5};
    // NOSONAR: el protocolo Subsonic exige md5(contraseña + sal) para el token
    // de autenticación; no es una elección de seguridad y no hay alternativa.
    let mut hasher = Md5::new(); // NOSONAR
    hasher.update(password.as_bytes());
    hasher.update(salt.as_bytes());
    a_hexadecimal(&hasher.finalize())
}

/// Arma la dirección completa de una petición, firmada.
///
/// Pura: no toca la red. Se le pasan la sal y la contraseña, arma la consulta y
/// devuelve el texto. Cada valor se codifica para la URL —el usuario puede
/// tener espacios o símbolos—; el token y la sal son hexadecimal y la versión y
/// el cliente son constantes, pero codificarlos igual no cuesta y no deja
/// ninguna frontera sin cubrir.
pub fn build_request_url(
    conn: &Connection,
    password: &str,
    salt: &str,
    endpoint: &str,
    params: &[(&str, &str)],
) -> String {
    let mut url = format!("{}/rest/{}.view", conn.base_url, endpoint);
    let mut consulta = vec![
        ("u".to_string(), conn.username.clone()),
        ("t".to_string(), token(password, salt)),
        ("s".to_string(), salt.to_string()),
        ("v".to_string(), API_VERSION.to_string()),
        ("c".to_string(), CLIENT_NAME.to_string()),
        ("f".to_string(), "json".to_string()),
    ];
    for (clave, valor) in params {
        consulta.push(((*clave).to_string(), (*valor).to_string()));
    }

    let codificada = consulta
        .iter()
        .map(|(clave, valor)| {
            format!(
                "{}={}",
                urlencoding::encode(clave),
                urlencoding::encode(valor)
            )
        })
        .collect::<Vec<_>>()
        .join("&");

    url.push('?');
    url.push_str(&codificada);
    url
}

// ───────────────────────────── Parseo (puro) ──────────────────────────────────

/// Abre el sobre `subsonic-response` y devuelve su contenido, o el error que el
/// servidor puso adentro.
///
/// Toda respuesta de Subsonic viene envuelta así, con `status` `"ok"` o
/// `"failed"`. Un `failed` trae un objeto `error` con código y mensaje; se
/// traduce a algo que la persona pueda leer en [`describir_error`].
pub fn abrir_sobre(body: &str) -> Result<serde_json::Value, String> {
    let json: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| "El servidor contestó algo que no se pudo leer.".to_string())?;

    let respuesta = json
        .get("subsonic-response")
        .ok_or_else(|| "La respuesta no parece de un servidor Subsonic.".to_string())?;

    let status = respuesta
        .get("status")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    if status == "ok" {
        return Ok(respuesta.clone());
    }

    let error = respuesta.get("error");
    let codigo = error.and_then(|e| e.get("code")).and_then(|c| c.as_i64());
    let mensaje = error
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .unwrap_or("");
    Err(describir_error(codigo, mensaje))
}

/// Traduce el código de error de Subsonic a algo legible.
///
/// Los códigos son los de la especificación. Las credenciales (40, 41) y el no
/// autorizado (50) se nombran aparte porque son los que la persona puede
/// arreglar; del resto se pasa el mensaje del servidor si lo trae.
pub fn describir_error(codigo: Option<i64>, mensaje: &str) -> String {
    let base = match codigo {
        Some(40) | Some(41) => "El servidor rechazó el usuario o la contraseña.",
        Some(50) => "El usuario no tiene permiso para esto.",
        Some(60) => "La cuenta de prueba del servidor venció.",
        Some(70) => "El servidor no encontró lo que se le pidió.",
        Some(30) => "El servidor es más viejo de lo que esta versión habla.",
        _ => "El servidor devolvió un error.",
    };
    let mensaje = mensaje.trim();
    if mensaje.is_empty() {
        base.to_string()
    } else {
        format!("{base} ({})", limpiar(mensaje, MAX_TEXTO))
    }
}

/// Lee la respuesta de `ping`.
pub fn parse_ping(body: &str) -> Result<ServerInfo, String> {
    let respuesta = abrir_sobre(body)?;
    Ok(ServerInfo {
        tipo: cadena_en(&respuesta, "type", MAX_TEXTO),
        server_version: cadena_en(&respuesta, "serverVersion", MAX_TEXTO),
    })
}

/// Lee la respuesta de `getAlbumList2`.
pub fn parse_album_list(body: &str) -> Result<Vec<RemoteAlbum>, String> {
    let respuesta = abrir_sobre(body)?;
    let crudos = respuesta
        .get("albumList2")
        .and_then(|l| l.get("album"))
        .cloned()
        .unwrap_or(serde_json::Value::Array(Vec::new()));

    Ok(albumes_desde(crudos))
}

/// Lee la respuesta de `getAlbum`: el álbum y sus pistas, ya ordenadas por
/// número de pista.
pub fn parse_album(body: &str) -> Result<(RemoteAlbum, Vec<RemoteSong>), String> {
    let respuesta = abrir_sobre(body)?;
    let album_json = respuesta
        .get("album")
        .ok_or_else(|| "El servidor no devolvió el álbum.".to_string())?;

    let album = album_desde(album_json)
        .ok_or_else(|| "El álbum que devolvió el servidor no tiene identificador.".to_string())?;

    let canciones_json = album_json
        .get("song")
        .cloned()
        .unwrap_or(serde_json::Value::Array(Vec::new()));
    let mut canciones = canciones_desde(canciones_json);
    canciones.sort_by_key(|c| c.track_no);

    Ok((album, canciones))
}

/// Lee la respuesta de `search3`.
pub fn parse_search(body: &str) -> Result<SearchResults, String> {
    let respuesta = abrir_sobre(body)?;
    let resultado = respuesta.get("searchResult3");

    let albums = resultado
        .and_then(|r| r.get("album"))
        .cloned()
        .map(albumes_desde)
        .unwrap_or_default();
    let songs = resultado
        .and_then(|r| r.get("song"))
        .cloned()
        .map(canciones_desde)
        .unwrap_or_default();

    Ok(SearchResults { albums, songs })
}

// ───────────────────────────── Mapeo y limpieza (puro) ────────────────────────

/// Convierte el arreglo crudo de álbumes en [`RemoteAlbum`] limpios, salteando
/// los que no tienen identificador.
fn albumes_desde(crudos: serde_json::Value) -> Vec<RemoteAlbum> {
    match crudos {
        serde_json::Value::Array(items) => items.iter().filter_map(album_desde).collect(),
        _ => Vec::new(),
    }
}

fn album_desde(crudo: &serde_json::Value) -> Option<RemoteAlbum> {
    let mut album: RemoteAlbum = serde_json::from_value(crudo.clone()).ok()?;
    album.id = limpiar(&album.id, MAX_ID);
    if album.id.is_empty() {
        return None;
    }
    album.name = limpiar(&album.name, MAX_TEXTO);
    album.artist = limpiar(&album.artist, MAX_TEXTO);
    album.cover_art = limpiar_opcional(album.cover_art, MAX_ID);
    Some(album)
}

/// Convierte el arreglo crudo de pistas en [`RemoteSong`] limpias, salteando las
/// que no tienen identificador o título.
fn canciones_desde(crudos: serde_json::Value) -> Vec<RemoteSong> {
    match crudos {
        serde_json::Value::Array(items) => items.iter().filter_map(cancion_desde).collect(),
        _ => Vec::new(),
    }
}

fn cancion_desde(crudo: &serde_json::Value) -> Option<RemoteSong> {
    let mut cancion: RemoteSong = serde_json::from_value(crudo.clone()).ok()?;
    cancion.id = limpiar(&cancion.id, MAX_ID);
    cancion.title = limpiar(&cancion.title, MAX_TEXTO);
    if cancion.id.is_empty() || cancion.title.is_empty() {
        return None;
    }
    cancion.artist = limpiar(&cancion.artist, MAX_TEXTO);
    cancion.album = limpiar(&cancion.album, MAX_TEXTO);
    cancion.album_artist = limpiar(&cancion.album_artist, MAX_TEXTO);
    cancion.cover_art = limpiar_opcional(cancion.cover_art, MAX_ID);
    if cancion.track_no < 0 {
        cancion.track_no = 0;
    }
    if cancion.duration < 0 {
        cancion.duration = 0;
    }
    Some(cancion)
}

/// Lee un campo de texto del objeto, recortado. Vacío si no está.
fn cadena_en(valor: &serde_json::Value, clave: &str, largo: usize) -> String {
    valor
        .get(clave)
        .and_then(|v| v.as_str())
        .map(|s| limpiar(s, largo))
        .unwrap_or_default()
}

/// Recorta un texto del servidor: sin caracteres de control y con un techo.
///
/// Igual que en la radio: estos textos van a una lista de la ventana, y un salto
/// de línea o un carácter de control adentro de un nombre rompe lo que lo
/// muestre.
fn limpiar(valor: &str, largo: usize) -> String {
    valor
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(largo)
        .collect()
}

fn limpiar_opcional(valor: Option<String>, largo: usize) -> Option<String> {
    let limpio = limpiar(&valor.unwrap_or_default(), largo);
    if limpio.is_empty() {
        None
    } else {
        Some(limpio)
    }
}

// ───────────────────────────── Cliente (I/O) ──────────────────────────────────

/// El cliente contra un servidor Subsonic. Bloqueante, como el resto del backend
/// de red (la radio, Last.fm): se lo llama desde un hilo aparte.
pub struct SubsonicClient {
    http: reqwest::blocking::Client,
    conn: Connection,
    password: Zeroizing<String>,
}

impl SubsonicClient {
    pub fn new(conn: Connection, password: Zeroizing<String>) -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder()
            .user_agent(concat!("vasak-resonance/", env!("CARGO_PKG_VERSION")))
            .timeout(TIMEOUT)
            // Sin `Referer` automático: en un redirect a otro origen, reqwest le
            // saca el userinfo y el fragmento a la URL previa pero **deja la
            // consulta**, así que el `u`/`t`/`s` firmado viajaría al nuevo origen
            // en la cabecera. Apagarlo corta esa fuga.
            .referer(false)
            .build()
            .map_err(|error| format!("No se pudo preparar el cliente HTTP: {error}"))?;
        Ok(Self {
            http,
            conn,
            password,
        })
    }

    /// Pide un endpoint y devuelve el cuerpo como texto, con una sal nueva.
    ///
    /// Los errores de `reqwest` se limpian con `without_url` antes de armar el
    /// texto: la dirección lleva el token de autenticación, y un error con la URL
    /// adentro terminaría en el diario del sistema y en la cara de quien usa la
    /// aplicación. El token es de un solo uso —cambia con la sal— pero no hay
    /// motivo para escribirlo a ningún lado.
    fn get(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<String, String> {
        let salt = generar_sal()?;
        let url = build_request_url(&self.conn, &self.password, &salt, endpoint, params);

        let respuesta = self.http.get(&url).send().map_err(|error| {
            format!("No se pudo contactar al servidor: {}", error.without_url())
        })?;

        let estado = respuesta.status();
        if !estado.is_success() {
            return Err(format!("El servidor contestó {}.", estado.as_u16()));
        }

        // Lectura acotada a `MAX_RESPUESTA`: `text()` cargaría el cuerpo entero
        // sin límite. El error de E/S no lleva la URL, así que no hay token que
        // filtrar acá.
        let mut cuerpo = Vec::new();
        respuesta
            .take(MAX_RESPUESTA)
            .read_to_end(&mut cuerpo)
            .map_err(|error| format!("No se pudo leer la respuesta del servidor: {error}"))?;

        String::from_utf8(cuerpo)
            .map_err(|_| "El servidor contestó algo que no es texto.".to_string())
    }

    /// Comprueba que el servidor contesta y las credenciales sirven.
    pub fn ping(&self) -> Result<ServerInfo, String> {
        parse_ping(&self.get("ping", &[])?)
    }

    /// Lista álbumes. `tipo` es el orden de Subsonic (`alphabeticalByName`,
    /// `newest`, `recent`, `frequent`, `random`, …).
    pub fn album_list(&self, tipo: &str, offset: u32) -> Result<Vec<RemoteAlbum>, String> {
        let size = TAMANO_PAGINA.to_string();
        let offset = offset.to_string();
        parse_album_list(&self.get(
            "getAlbumList2",
            &[("type", tipo), ("size", &size), ("offset", &offset)],
        )?)
    }

    /// Un álbum con sus pistas.
    pub fn album(&self, id: &str) -> Result<(RemoteAlbum, Vec<RemoteSong>), String> {
        parse_album(&self.get("getAlbum", &[("id", id)])?)
    }

    /// Busca álbumes y pistas por texto.
    pub fn search(&self, query: &str) -> Result<SearchResults, String> {
        parse_search(&self.get("search3", &[("query", query)])?)
    }

    /// La dirección de stream de una pista, firmada y lista para el reproductor.
    ///
    /// No se le da a la ventana: lleva el token de autenticación. La arma el
    /// backend y se la pasa a ffmpeg, igual que la dirección de una emisora.
    pub fn stream_url(&self, id: &str) -> Result<String, String> {
        let salt = generar_sal()?;
        Ok(build_request_url(
            &self.conn,
            &self.password,
            &salt,
            "stream",
            &[("id", id)],
        ))
    }

    /// Un identificador **sin secreto** de esta conexión, para distinguir una
    /// pista de otra que tenga el mismo id en otro servidor. Es la dirección del
    /// servidor —ya visible en la ventana, no lleva token ni contraseña—, no la
    /// URL firmada. Ver `public_id` en `subsonic_play_song`.
    pub fn fuente_id(&self) -> &str {
        &self.conn.base_url
    }
}

#[cfg(test)]
mod pruebas {
    use super::*;

    fn conexion() -> Connection {
        Connection::new("http://nas.local:4533", "ana").unwrap()
    }

    // ── normalizar_base y Connection ────────────────────────────────────────

    #[test]
    fn la_base_acepta_localhost_y_hosts_de_una_etiqueta() {
        assert_eq!(
            normalizar_base("http://localhost:4533").unwrap(),
            "http://localhost:4533"
        );
        assert_eq!(normalizar_base("http://nas").unwrap(), "http://nas");
        assert_eq!(
            normalizar_base("https://musica.ejemplo.com").unwrap(),
            "https://musica.ejemplo.com"
        );
    }

    #[test]
    fn la_base_pierde_la_barra_final_y_los_espacios() {
        assert_eq!(
            normalizar_base("  http://nas:4533/  ").unwrap(),
            "http://nas:4533"
        );
        assert_eq!(
            normalizar_base("http://nas/navidrome///").unwrap(),
            "http://nas/navidrome"
        );
    }

    #[test]
    fn la_base_rechaza_vacio_esquemas_raros_y_falta_de_host() {
        for mala in [
            "",
            "   ",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://nas/musica",
            "nas:4533",
            "no es una url",
            "http://",
        ] {
            assert!(
                normalizar_base(mala).is_err(),
                "tendría que rechazar {mala:?}"
            );
        }
    }

    #[test]
    fn la_base_rechaza_usuario_y_contrasena_embebidos() {
        for mala in [
            "http://user:pass@nas:4533",
            "http://user@nas",
            "https://:pass@nas",
        ] {
            assert!(
                normalizar_base(mala).is_err(),
                "tendría que rechazar {mala:?}"
            );
            assert!(
                Connection::new(mala, "ana").is_err(),
                "Connection::new tendría que rechazar {mala:?}"
            );
        }
    }

    #[test]
    fn la_base_rechaza_consulta_y_fragmento() {
        for mala in [
            "http://nas:4533?x=1",
            "http://nas:4533/#frag",
            "http://nas:4533/?u=ana",
        ] {
            assert!(
                normalizar_base(mala).is_err(),
                "tendría que rechazar {mala:?}"
            );
            assert!(
                Connection::new(mala, "ana").is_err(),
                "Connection::new tendría que rechazar {mala:?}"
            );
        }
        assert_eq!(
            normalizar_base("http://nas:4533").unwrap(),
            "http://nas:4533"
        );
    }

    #[test]
    fn la_base_sin_userinfo_sigue_siendo_valida() {
        assert_eq!(
            normalizar_base("http://nas:4533").unwrap(),
            "http://nas:4533"
        );
        assert_eq!(
            normalizar_base("https://nas.local").unwrap(),
            "https://nas.local"
        );
        assert_eq!(
            Connection::new("http://nas:4533", "ana").unwrap().base_url,
            "http://nas:4533"
        );
    }

    #[test]
    fn la_fuente_id_es_la_base_y_distingue_servidores() {
        let a = SubsonicClient::new(
            Connection::new("http://nas-a:4533", "ana").unwrap(),
            Zeroizing::new("x".to_string()),
        )
        .unwrap();
        let b = SubsonicClient::new(
            Connection::new("http://nas-b:4533", "ana").unwrap(),
            Zeroizing::new("x".to_string()),
        )
        .unwrap();
        assert_eq!(a.fuente_id(), "http://nas-a:4533");
        assert_eq!(b.fuente_id(), "http://nas-b:4533");
        assert_ne!(a.fuente_id(), b.fuente_id());
    }

    #[test]
    fn la_conexion_normaliza_la_base_y_recorta_el_usuario() {
        let conn = Connection::new("http://nas:4533/", "  ana ").unwrap();
        assert_eq!(conn.base_url, "http://nas:4533");
        assert_eq!(conn.username, "ana");
    }

    #[test]
    fn la_conexion_rechaza_usuario_vacio_o_con_control() {
        assert!(Connection::new("http://nas", "").is_err());
        assert!(Connection::new("http://nas", "   ").is_err());
        assert!(Connection::new("http://nas", "ana\nroot").is_err());
        assert!(Connection::new("http://nas", "ana\0").is_err());
    }

    #[test]
    fn la_conexion_propaga_el_error_de_la_base() {
        assert!(Connection::new("javascript:alert(1)", "ana").is_err());
    }

    // ── autenticación ───────────────────────────────────────────────────────

    /// El valor esperado está calculado afuera (`printf sesameabc123 | md5sum`),
    /// no con este código: si el token sumara en otro orden o con otro
    /// separador, la prueba lo atrapa.
    #[test]
    fn el_token_es_el_md5_de_contrasena_y_sal_pegadas() {
        assert_eq!(
            token("sesame", "abc123"),
            "7600940f0a03c5bd5564126c7cd9080e"
        );
    }

    #[test]
    fn el_token_depende_del_orden_de_contrasena_y_sal() {
        assert_ne!(token("sesame", "abc123"), token("abc123", "sesame"));
    }

    #[test]
    fn el_token_cambia_con_la_sal() {
        assert_ne!(token("sesame", "a"), token("sesame", "b"));
    }

    #[test]
    fn la_sal_son_treinta_y_dos_hexadecimales() {
        let sal = generar_sal().unwrap();
        assert_eq!(sal.len(), 32, "dieciséis bytes en hexadecimal: {sal}");
        assert!(
            sal.chars().all(|c| c.is_ascii_hexdigit()),
            "sólo hexadecimal: {sal}"
        );
    }

    #[test]
    fn dos_sales_seguidas_no_coinciden() {
        assert_ne!(generar_sal().unwrap(), generar_sal().unwrap());
    }

    // ── build_request_url ───────────────────────────────────────────────────

    fn parametros_de(url: &str) -> Vec<(String, String)> {
        let consulta = url.split_once('?').expect("la URL lleva consulta").1;
        reqwest::Url::parse(&format!("http://x/?{consulta}"))
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    fn valor<'a>(pares: &'a [(String, String)], clave: &str) -> Option<&'a str> {
        pares
            .iter()
            .find(|(k, _)| k == clave)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn la_url_lleva_la_ruta_rest_y_la_firma() {
        let url = build_request_url(&conexion(), "sesame", "abc123", "ping", &[]);
        assert!(
            url.starts_with("http://nas.local:4533/rest/ping.view?"),
            "{url}"
        );

        let pares = parametros_de(&url);
        assert_eq!(valor(&pares, "u"), Some("ana"));
        assert_eq!(valor(&pares, "t"), Some("7600940f0a03c5bd5564126c7cd9080e"));
        assert_eq!(valor(&pares, "s"), Some("abc123"));
        assert_eq!(valor(&pares, "v"), Some("1.16.1"));
        assert_eq!(valor(&pares, "c"), Some("vasak-resonance"));
        assert_eq!(valor(&pares, "f"), Some("json"));
    }

    #[test]
    fn la_url_nunca_lleva_la_contrasena() {
        let url = build_request_url(&conexion(), "sesame", "abc123", "ping", &[]);
        assert!(!url.contains("sesame"), "la contraseña viajó: {url}");
    }

    #[test]
    fn la_url_agrega_los_parametros_extra() {
        let url = build_request_url(
            &conexion(),
            "sesame",
            "abc123",
            "getAlbumList2",
            &[("type", "newest"), ("size", "100"), ("offset", "200")],
        );
        let pares = parametros_de(&url);
        assert_eq!(valor(&pares, "type"), Some("newest"));
        assert_eq!(valor(&pares, "size"), Some("100"));
        assert_eq!(valor(&pares, "offset"), Some("200"));
    }

    #[test]
    fn la_url_codifica_los_valores() {
        let conn = Connection::new("http://nas", "ana maría").unwrap();
        let url = build_request_url(
            &conn,
            "x",
            "s",
            "search3",
            &[("query", "Patricio Rey & los \"Redonditos\"")],
        );
        assert!(url.contains("u=ana%20mar%C3%ADa"), "{url}");
        assert!(!url.contains("ana maría"), "{url}");
        assert!(
            !url.contains(" & "),
            "el & del valor no puede partir la consulta: {url}"
        );

        // Y lo que lee el servidor es el valor original, intacto.
        let pares = parametros_de(&url);
        assert_eq!(valor(&pares, "u"), Some("ana maría"));
        assert_eq!(
            valor(&pares, "query"),
            Some("Patricio Rey & los \"Redonditos\"")
        );
    }

    #[test]
    fn la_url_no_duplica_barras_con_una_base_con_barra_final() {
        let conn = Connection::new("http://nas:4533/", "ana").unwrap();
        let url = build_request_url(&conn, "x", "s", "ping", &[]);
        assert!(url.starts_with("http://nas:4533/rest/ping.view?"), "{url}");
        assert!(!url.contains("//rest"), "{url}");
    }

    // ── abrir_sobre ─────────────────────────────────────────────────────────

    const PING_OK: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","serverVersion":"0.53.3 (13ead5f)","openSubsonic":true}}"#;

    #[test]
    fn el_sobre_ok_devuelve_el_contenido() {
        let respuesta = abrir_sobre(PING_OK).unwrap();
        assert_eq!(respuesta["status"], "ok");
        assert_eq!(respuesta["type"], "navidrome");
    }

    #[test]
    fn el_sobre_failed_devuelve_el_error_traducido() {
        let cuerpo = r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":40,"message":"Wrong username or password"}}}"#;
        let error = abrir_sobre(cuerpo).unwrap_err();
        assert!(error.contains("usuario o la contraseña"), "{error}");
        assert!(error.contains("Wrong username or password"), "{error}");
    }

    #[test]
    fn el_sobre_sin_status_no_cuenta_como_ok() {
        let cuerpo = r#"{"subsonic-response":{"version":"1.16.1"}}"#;
        assert!(abrir_sobre(cuerpo).is_err());
    }

    #[test]
    fn el_sobre_failed_sin_objeto_de_error_igual_falla() {
        let cuerpo = r#"{"subsonic-response":{"status":"failed"}}"#;
        let error = abrir_sobre(cuerpo).unwrap_err();
        assert_eq!(error, "El servidor devolvió un error.");
    }

    #[test]
    fn el_sobre_rechaza_json_invalido() {
        assert!(abrir_sobre("<html>502 Bad Gateway</html>").is_err());
        assert!(abrir_sobre("").is_err());
    }

    #[test]
    fn el_sobre_rechaza_json_que_no_es_subsonic() {
        let error = abrir_sobre(r#"{"hola":"mundo"}"#).unwrap_err();
        assert!(error.contains("Subsonic"), "{error}");
    }

    // ── describir_error ─────────────────────────────────────────────────────

    #[test]
    fn el_error_de_credenciales_menciona_usuario_y_contrasena() {
        for codigo in [40, 41] {
            let texto = describir_error(Some(codigo), "");
            assert!(texto.contains("usuario"), "{codigo}: {texto}");
            assert!(texto.contains("contraseña"), "{codigo}: {texto}");
        }
    }

    #[test]
    fn el_error_50_habla_de_permiso() {
        assert!(describir_error(Some(50), "").contains("permiso"));
    }

    #[test]
    fn el_error_70_habla_de_no_encontrado() {
        assert!(describir_error(Some(70), "").contains("no encontró"));
    }

    #[test]
    fn el_error_30_habla_de_version() {
        assert!(describir_error(Some(30), "").contains("viejo"));
    }

    #[test]
    fn un_codigo_desconocido_o_ausente_da_el_mensaje_generico() {
        assert_eq!(
            describir_error(Some(999), ""),
            "El servidor devolvió un error."
        );
        assert_eq!(describir_error(None, ""), "El servidor devolvió un error.");
    }

    #[test]
    fn el_error_incluye_el_mensaje_del_servidor_limpio() {
        let texto = describir_error(Some(0), "  algo\nsalió\tmal \u{7} ");
        assert!(texto.ends_with("(algosaliómal )"), "{texto:?}");
        assert!(!texto.chars().any(|c| c.is_control()), "{texto:?}");
    }

    #[test]
    fn el_mensaje_del_servidor_se_recorta() {
        let largo = "x".repeat(5000);
        let texto = describir_error(Some(0), &largo);
        assert!(texto.chars().count() < 500, "{}", texto.chars().count());
    }

    // ── parse_ping ──────────────────────────────────────────────────────────

    #[test]
    fn el_ping_ok_lee_tipo_y_version_del_servidor() {
        let info = parse_ping(PING_OK).unwrap();
        assert_eq!(info.tipo, "navidrome");
        assert_eq!(info.server_version, "0.53.3 (13ead5f)");
    }

    #[test]
    fn el_ping_de_un_servidor_viejo_deja_tipo_y_version_vacios() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","version":"1.8.0"}}"#;
        let info = parse_ping(cuerpo).unwrap();
        assert_eq!(info.tipo, "");
        assert_eq!(info.server_version, "");
    }

    #[test]
    fn el_ping_con_credenciales_malas_falla() {
        let cuerpo = r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":40,"message":"Wrong username or password"}}}"#;
        let error = parse_ping(cuerpo).unwrap_err();
        assert!(error.contains("contraseña"), "{error}");
    }

    // ── parse_album_list ────────────────────────────────────────────────────

    const LISTA: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","albumList2":{"album":[
        {"id":"al-1","name":"¡Gulp!","artist":"Patricio Rey y sus Redonditos de Ricota","artistId":"ar-1","coverArt":"al-1_6543","songCount":9,"duration":2310,"year":1985,"created":"2024-01-02T03:04:05Z"},
        {"id":"al-2","name":"Oktubre","artist":"Patricio Rey y sus Redonditos de Ricota","songCount":8,"duration":2100},
        {"name":"Sin identificador","artist":"Nadie","songCount":1},
        {"id":"","name":"Con id vacío","songCount":1}
    ]}}}"#;

    #[test]
    fn la_lista_de_albumes_mapea_los_campos() {
        let albumes = parse_album_list(LISTA).unwrap();
        assert_eq!(albumes.len(), 2);

        let gulp = &albumes[0];
        assert_eq!(gulp.id, "al-1");
        assert_eq!(gulp.name, "¡Gulp!");
        assert_eq!(gulp.artist, "Patricio Rey y sus Redonditos de Ricota");
        assert_eq!(gulp.song_count, 9);
        assert_eq!(gulp.duration, 2310);
        assert_eq!(gulp.year, Some(1985));
        assert_eq!(gulp.cover_art.as_deref(), Some("al-1_6543"));
    }

    #[test]
    fn la_lista_de_albumes_tolera_campos_ausentes() {
        let albumes = parse_album_list(LISTA).unwrap();
        let oktubre = &albumes[1];
        assert_eq!(oktubre.year, None);
        assert_eq!(oktubre.cover_art, None);
    }

    #[test]
    fn la_lista_de_albumes_descarta_los_que_no_tienen_id() {
        let albumes = parse_album_list(LISTA).unwrap();
        assert!(albumes.iter().all(|a| !a.id.is_empty()));
        assert!(albumes.iter().all(|a| a.name != "Sin identificador"));
        assert!(albumes.iter().all(|a| a.name != "Con id vacío"));
    }

    #[test]
    fn la_lista_de_albumes_limpia_los_nombres() {
        let largo = "A".repeat(1000);
        let cuerpo = format!(
            r#"{{"subsonic-response":{{"status":"ok","albumList2":{{"album":[
                {{"id":"x","name":"Dos\nlíneas\u0007","artist":"{largo}","coverArt":"c\no"}}
            ]}}}}}}"#
        );
        let albumes = parse_album_list(&cuerpo).unwrap();
        assert_eq!(albumes.len(), 1);
        assert_eq!(albumes[0].name, "Doslíneas");
        assert_eq!(albumes[0].artist.chars().count(), 400);
        assert_eq!(albumes[0].cover_art.as_deref(), Some("co"));
    }

    #[test]
    fn la_lista_de_albumes_recorta_el_id() {
        let largo = "9".repeat(1000);
        let cuerpo = format!(
            r#"{{"subsonic-response":{{"status":"ok","albumList2":{{"album":[
                {{"id":"{largo}","name":"X"}}
            ]}}}}}}"#
        );
        let albumes = parse_album_list(&cuerpo).unwrap();
        assert_eq!(albumes[0].id.chars().count(), 256);
    }

    #[test]
    fn la_lista_de_albumes_vacia_o_ausente_da_una_lista_vacia() {
        let vacia = r#"{"subsonic-response":{"status":"ok","albumList2":{}}}"#;
        assert!(parse_album_list(vacia).unwrap().is_empty());
        let sin_clave = r#"{"subsonic-response":{"status":"ok"}}"#;
        assert!(parse_album_list(sin_clave).unwrap().is_empty());
        let arreglo_vacio = r#"{"subsonic-response":{"status":"ok","albumList2":{"album":[]}}}"#;
        assert!(parse_album_list(arreglo_vacio).unwrap().is_empty());
    }

    #[test]
    fn la_lista_de_albumes_con_error_del_servidor_falla() {
        let cuerpo = r#"{"subsonic-response":{"status":"failed","error":{"code":50,"message":"not authorized"}}}"#;
        assert!(parse_album_list(cuerpo).unwrap_err().contains("permiso"));
    }

    // ── parse_album ─────────────────────────────────────────────────────────

    const ALBUM: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","album":{
        "id":"al-1","name":"¡Gulp!","artist":"Patricio Rey y sus Redonditos de Ricota","coverArt":"al-1_6543","songCount":4,"duration":900,"year":1985,
        "song":[
            {"id":"s-3","title":"Vamos las bandas","album":"¡Gulp!","artist":"Los Redondos","track":3,"duration":250,"coverArt":"al-1_6543","albumArtist":"Los Redondos"},
            {"id":"s-1","title":"Ya nadie va a escuchar tu remera","album":"¡Gulp!","artist":"Los Redondos","track":1,"duration":300},
            {"title":"Sin id","track":2},
            {"id":"s-x","track":5},
            {"id":"s-2","title":"Un poco de amor francés","album":"¡Gulp!","artist":"Los Redondos","track":2,"duration":350}
        ]}}}"#;

    #[test]
    fn el_album_devuelve_cabecera_y_pistas() {
        let (album, canciones) = parse_album(ALBUM).unwrap();
        assert_eq!(album.id, "al-1");
        assert_eq!(album.name, "¡Gulp!");
        assert_eq!(album.year, Some(1985));
        assert_eq!(canciones.len(), 3);
    }

    #[test]
    fn las_pistas_del_album_salen_ordenadas_por_numero() {
        let (_, canciones) = parse_album(ALBUM).unwrap();
        let ids: Vec<&str> = canciones.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["s-1", "s-2", "s-3"]);
        let numeros: Vec<i64> = canciones.iter().map(|c| c.track_no).collect();
        assert_eq!(numeros, [1, 2, 3]);
    }

    #[test]
    fn el_album_descarta_pistas_sin_id_o_sin_titulo() {
        let (_, canciones) = parse_album(ALBUM).unwrap();
        assert!(canciones.iter().all(|c| c.id != "s-x"));
        assert!(canciones.iter().all(|c| c.title != "Sin id"));
    }

    #[test]
    fn la_pista_mapea_sus_campos_y_el_artista_del_album_puede_faltar() {
        let (_, canciones) = parse_album(ALBUM).unwrap();
        let primera = &canciones[0];
        assert_eq!(primera.title, "Ya nadie va a escuchar tu remera");
        assert_eq!(primera.artist, "Los Redondos");
        assert_eq!(primera.album, "¡Gulp!");
        assert_eq!(primera.duration, 300);
        assert_eq!(primera.album_artist, "");
        assert_eq!(primera.cover_art, None);

        let tercera = &canciones[2];
        assert_eq!(tercera.album_artist, "Los Redondos");
        assert_eq!(tercera.cover_art.as_deref(), Some("al-1_6543"));
    }

    #[test]
    fn la_pista_sin_numero_queda_en_cero_y_va_primera() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","album":{"id":"a","name":"A","song":[
            {"id":"2","title":"Dos","track":2},
            {"id":"0","title":"Sin número"}
        ]}}}"#;
        let (_, canciones) = parse_album(cuerpo).unwrap();
        assert_eq!(canciones[0].id, "0");
        assert_eq!(canciones[0].track_no, 0);
    }

    #[test]
    fn la_pista_con_numero_o_duracion_negativos_queda_en_cero() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","album":{"id":"a","name":"A","song":[
            {"id":"1","title":"Rara","track":-7,"duration":-30}
        ]}}}"#;
        let (_, canciones) = parse_album(cuerpo).unwrap();
        assert_eq!(canciones[0].track_no, 0);
        assert_eq!(canciones[0].duration, 0);
    }

    #[test]
    fn la_pista_limpia_sus_textos() {
        let largo = "T".repeat(1000);
        let cuerpo = format!(
            r#"{{"subsonic-response":{{"status":"ok","album":{{"id":"a","name":"A","song":[
                {{"id":"1","title":"Con\nsalto\u0000","artist":"{largo}","album":"\u001b[31mRojo"}}
            ]}}}}}}"#
        );
        let (_, canciones) = parse_album(&cuerpo).unwrap();
        assert_eq!(canciones[0].title, "Consalto");
        assert_eq!(canciones[0].artist.chars().count(), 400);
        assert_eq!(canciones[0].album, "[31mRojo");
    }

    #[test]
    fn el_album_sin_pistas_devuelve_lista_vacia() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","album":{"id":"a","name":"Vacío"}}}"#;
        let (album, canciones) = parse_album(cuerpo).unwrap();
        assert_eq!(album.name, "Vacío");
        assert!(canciones.is_empty());
    }

    #[test]
    fn el_album_sin_identificador_falla() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","album":{"name":"Sin id","song":[]}}}"#;
        assert!(parse_album(cuerpo).is_err());
    }

    #[test]
    fn la_respuesta_sin_album_falla() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok"}}"#;
        assert!(parse_album(cuerpo).is_err());
    }

    #[test]
    fn el_album_inexistente_se_explica_como_no_encontrado() {
        let cuerpo = r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"Album not found"}}}"#;
        let error = parse_album(cuerpo).unwrap_err();
        assert!(error.contains("no encontró"), "{error}");
    }

    // ── parse_search ────────────────────────────────────────────────────────

    #[test]
    fn la_busqueda_separa_albumes_y_pistas() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","searchResult3":{
            "album":[{"id":"al-1","name":"Oktubre","artist":"Los Redondos","songCount":8},{"name":"sin id"}],
            "song":[{"id":"s-1","title":"Jijiji","artist":"Los Redondos","album":"Luzbelito","track":4,"duration":240},{"id":"s-2"}],
            "artist":[{"id":"ar-1","name":"Los Redondos"}]
        }}}"#;
        let resultados = parse_search(cuerpo).unwrap();
        assert_eq!(resultados.albums.len(), 1);
        assert_eq!(resultados.albums[0].name, "Oktubre");
        assert_eq!(resultados.songs.len(), 1);
        assert_eq!(resultados.songs[0].title, "Jijiji");
        assert_eq!(resultados.songs[0].duration, 240);
    }

    #[test]
    fn la_busqueda_sin_resultados_viene_vacia() {
        let vacio = r#"{"subsonic-response":{"status":"ok","searchResult3":{}}}"#;
        assert_eq!(parse_search(vacio).unwrap(), SearchResults::default());
        let sin_clave = r#"{"subsonic-response":{"status":"ok"}}"#;
        assert_eq!(parse_search(sin_clave).unwrap(), SearchResults::default());
    }

    #[test]
    fn la_busqueda_con_solo_pistas_deja_los_albumes_vacios() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","searchResult3":{"song":[{"id":"s","title":"T"}]}}}"#;
        let resultados = parse_search(cuerpo).unwrap();
        assert!(resultados.albums.is_empty());
        assert_eq!(resultados.songs.len(), 1);
    }

    #[test]
    fn la_busqueda_con_error_del_servidor_falla() {
        let cuerpo =
            r#"{"subsonic-response":{"status":"failed","error":{"code":40,"message":"x"}}}"#;
        assert!(parse_search(cuerpo).is_err());
    }

    // ── Bordes de la limpieza y del sobre ───────────────────────────────────

    #[test]
    fn el_error_60_habla_de_la_cuenta_de_prueba() {
        assert!(describir_error(Some(60), "").contains("prueba"));
    }

    #[test]
    fn el_error_con_mensaje_en_blanco_no_agrega_parentesis() {
        assert_eq!(
            describir_error(Some(50), "   \n "),
            "El usuario no tiene permiso para esto."
        );
    }

    #[test]
    fn el_sobre_failed_sin_codigo_ni_mensaje_da_el_generico() {
        let cuerpo = r#"{"subsonic-response":{"status":"failed"}}"#;
        assert_eq!(
            abrir_sobre(cuerpo).unwrap_err(),
            "El servidor devolvió un error."
        );
    }

    #[test]
    fn el_sobre_failed_pasa_codigo_y_mensaje_a_la_traduccion() {
        let cuerpo =
            r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"no hay"}}}"#;
        let error = abrir_sobre(cuerpo).unwrap_err();
        assert!(error.contains("no encontró"), "{error}");
        assert!(error.ends_with("(no hay)"), "{error}");
    }

    #[test]
    fn el_sobre_con_status_que_no_es_texto_no_cuenta_como_ok() {
        let cuerpo = r#"{"subsonic-response":{"status":1}}"#;
        assert!(abrir_sobre(cuerpo).is_err());
    }

    #[test]
    fn limpiar_saca_controles_y_respeta_el_tope() {
        assert_eq!(limpiar("  a\u{0}b\u{1b}c\r\n ", 10), "abc");
        assert_eq!(limpiar("abcdef", 3), "abc");
        assert_eq!(limpiar("ñandú", 3), "ñan");
        assert_eq!(limpiar("\u{7}\u{8}", 10), "");
    }

    #[test]
    fn limpiar_opcional_devuelve_none_si_queda_vacio() {
        assert_eq!(limpiar_opcional(None, MAX_ID), None);
        assert_eq!(limpiar_opcional(Some("  \u{7} ".to_string()), MAX_ID), None);
        assert_eq!(
            limpiar_opcional(Some(" c1 ".to_string()), MAX_ID),
            Some("c1".to_string())
        );
    }

    #[test]
    fn limpiar_opcional_recorta_al_tope() {
        let largo = "z".repeat(MAX_ID + 50);
        let limpio = limpiar_opcional(Some(largo), MAX_ID).unwrap();
        assert_eq!(limpio.chars().count(), MAX_ID);
    }

    #[test]
    fn cadena_en_devuelve_vacio_si_falta_o_no_es_texto() {
        let valor = serde_json::json!({"a": "  hola\n", "n": 5});
        assert_eq!(cadena_en(&valor, "a", MAX_TEXTO), "hola");
        assert_eq!(cadena_en(&valor, "n", MAX_TEXTO), "");
        assert_eq!(cadena_en(&valor, "no_esta", MAX_TEXTO), "");
        assert_eq!(cadena_en(&valor, "a", 2), "ho");
    }

    #[test]
    fn album_desde_rechaza_lo_que_no_es_un_objeto_de_album() {
        assert!(album_desde(&serde_json::json!("texto")).is_none());
        assert!(album_desde(&serde_json::json!({"name": "sin id"})).is_none());
        assert!(album_desde(&serde_json::json!({"id": 7, "name": "id numérico"})).is_none());
    }

    #[test]
    fn album_desde_rechaza_un_id_que_queda_vacio_tras_limpiar() {
        assert!(album_desde(&serde_json::json!({"id": " \u{7} ", "name": "x"})).is_none());
    }

    #[test]
    fn album_desde_recorta_id_nombre_y_artista_a_sus_topes() {
        let crudo = serde_json::json!({
            "id": "i".repeat(MAX_ID + 10),
            "name": "n".repeat(MAX_TEXTO + 10),
            "artist": "a".repeat(MAX_TEXTO + 10),
            "coverArt": "c".repeat(MAX_ID + 10),
        });
        let album = album_desde(&crudo).unwrap();
        assert_eq!(album.id.chars().count(), MAX_ID);
        assert_eq!(album.name.chars().count(), MAX_TEXTO);
        assert_eq!(album.artist.chars().count(), MAX_TEXTO);
        assert_eq!(album.cover_art.unwrap().chars().count(), MAX_ID);
    }

    #[test]
    fn album_desde_deja_la_portada_en_none_si_viene_en_blanco() {
        let album =
            album_desde(&serde_json::json!({"id": "a", "name": "x", "coverArt": "  "})).unwrap();
        assert_eq!(album.cover_art, None);
    }

    #[test]
    fn cancion_desde_rechaza_lo_que_no_es_una_pista() {
        assert!(cancion_desde(&serde_json::json!(null)).is_none());
        assert!(cancion_desde(&serde_json::json!({"id": "1"})).is_none());
        assert!(cancion_desde(&serde_json::json!({"id": "1", "title": " \u{7} "})).is_none());
        assert!(cancion_desde(&serde_json::json!({"id": "\n", "title": "T"})).is_none());
    }

    #[test]
    fn cancion_desde_recorta_todos_los_textos_a_sus_topes() {
        let crudo = serde_json::json!({
            "id": "i".repeat(MAX_ID + 10),
            "title": "t".repeat(MAX_TEXTO + 10),
            "artist": "a".repeat(MAX_TEXTO + 10),
            "album": "b".repeat(MAX_TEXTO + 10),
            "albumArtist": "c".repeat(MAX_TEXTO + 10),
            "coverArt": "k".repeat(MAX_ID + 10),
        });
        let cancion = cancion_desde(&crudo).unwrap();
        assert_eq!(cancion.id.chars().count(), MAX_ID);
        assert_eq!(cancion.title.chars().count(), MAX_TEXTO);
        assert_eq!(cancion.artist.chars().count(), MAX_TEXTO);
        assert_eq!(cancion.album.chars().count(), MAX_TEXTO);
        assert_eq!(cancion.album_artist.chars().count(), MAX_TEXTO);
        assert_eq!(cancion.cover_art.unwrap().chars().count(), MAX_ID);
    }

    #[test]
    fn albumes_y_canciones_desde_algo_que_no_es_arreglo_dan_lista_vacia() {
        assert!(albumes_desde(serde_json::json!({"id": "a"})).is_empty());
        assert!(albumes_desde(serde_json::json!("x")).is_empty());
        assert!(canciones_desde(serde_json::json!({"id": "a", "title": "t"})).is_empty());
        assert!(canciones_desde(serde_json::Value::Null).is_empty());
    }

    // ── Rutas de error y de forma inesperada de los parse_* ─────────────────

    #[test]
    fn el_ping_con_cuerpo_ilegible_o_sin_sobre_falla() {
        assert!(parse_ping("no es json").is_err());
        assert!(parse_ping(r#"{"otra":"cosa"}"#).is_err());
    }

    #[test]
    fn el_ping_recorta_tipo_y_version_largos() {
        let largo = "v".repeat(MAX_TEXTO + 50);
        let cuerpo = format!(
            r#"{{"subsonic-response":{{"status":"ok","type":"{largo}","serverVersion":"{largo}"}}}}"#
        );
        let info = parse_ping(&cuerpo).unwrap();
        assert_eq!(info.tipo.chars().count(), MAX_TEXTO);
        assert_eq!(info.server_version.chars().count(), MAX_TEXTO);
    }

    #[test]
    fn la_lista_de_albumes_con_album_que_no_es_arreglo_viene_vacia() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","albumList2":{"album":{"id":"a"}}}}"#;
        assert!(parse_album_list(cuerpo).unwrap().is_empty());
    }

    #[test]
    fn la_lista_de_albumes_con_cuerpo_ilegible_falla() {
        assert!(parse_album_list("").is_err());
        assert!(parse_album_list(r#"{"x":1}"#).is_err());
    }

    #[test]
    fn el_album_con_cuerpo_ilegible_falla() {
        assert!(parse_album("<html>").is_err());
    }

    #[test]
    fn el_album_con_pistas_que_no_son_arreglo_devuelve_pistas_vacias() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","album":{"id":"a","name":"A","song":{"id":"s","title":"T"}}}}"#;
        let (album, pistas) = parse_album(cuerpo).unwrap();
        assert_eq!(album.id, "a");
        assert!(pistas.is_empty());
    }

    #[test]
    fn la_busqueda_con_cuerpo_ilegible_o_sin_sobre_falla() {
        assert!(parse_search("{").is_err());
        assert!(parse_search(r#"{"otra":"cosa"}"#).is_err());
    }

    #[test]
    fn la_busqueda_con_solo_albumes_deja_las_pistas_vacias() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","searchResult3":{"album":[{"id":"a","name":"A"}]}}}"#;
        let resultados = parse_search(cuerpo).unwrap();
        assert_eq!(resultados.albums.len(), 1);
        assert!(resultados.songs.is_empty());
    }

    #[test]
    fn la_busqueda_descarta_entradas_invalidas_de_ambas_listas() {
        let cuerpo = r#"{"subsonic-response":{"status":"ok","searchResult3":{
            "album":[{"name":"sin id"},{"id":"a","name":"A"}],
            "song":[{"id":"s"},{"id":"s2","title":"T"}]}}}"#;
        let resultados = parse_search(cuerpo).unwrap();
        assert_eq!(resultados.albums.len(), 1);
        assert_eq!(resultados.songs.len(), 1);
        assert_eq!(resultados.songs[0].id, "s2");
    }
}
