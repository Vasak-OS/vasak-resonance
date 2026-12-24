//! Dónde queda guardado el servidor Subsonic, y cómo se arma el cliente con lo
//! guardado.
//!
//! Dos lugares, por lo que es cada cosa:
//!
//! - La **dirección y el usuario** son configuración, no secretos: van a la
//!   tabla `settings` de la base, al lado del usuario de Last.fm. Se pueden leer
//!   sin desbloquear nada.
//! - La **contraseña** es un secreto: va al **llavero del sistema**
//!   (`vasak-keyring`, por el Secret Service estándar). Nunca a la base ni a la
//!   configuración en claro.
//!
//! El llavero es de Linux, así que todo lo que lo toca está detrás de un
//! `cfg(target_os = "linux")`, con un apunte para los demás sistemas que deja
//! compilar sin él. En la práctica la aplicación es de Linux, y el CI también.

use zeroize::Zeroizing;

use crate::db::{get_database_path, get_setting, open_database, set_setting};
use crate::subsonic::{Connection, SubsonicClient};

/// La dirección del servidor, en la tabla `settings`.
const CLAVE_URL: &str = "subsonic_url";
/// El usuario del servidor, en la tabla `settings`.
const CLAVE_USUARIO: &str = "subsonic_user";

/// El servicio con el que se guarda la contraseña en el llavero. La entrada se
/// distingue por la dirección del servidor, así que cambiar de servidor no pisa
/// la contraseña del anterior.
#[cfg(target_os = "linux")]
const SERVICIO_LLAVERO: &str = "vasak-resonance";

/// Lo que la ventana necesita para dibujar —o no— la sección del servidor.
#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct SubsonicStatus {
    /// Si hay un servidor configurado. Sin esto, la sección ofrece conectarse.
    pub configured: bool,
    /// La dirección guardada, para mostrarla. Vacía si no hay.
    pub url: String,
    /// El usuario guardado. Vacío si no hay.
    pub username: String,
}

/// El servidor guardado, si hay uno completo.
pub fn load_connection() -> Result<Option<Connection>, String> {
    let db_path = get_database_path()?;
    let conn = open_database(&db_path)?;

    let url = get_setting(&conn, CLAVE_URL).unwrap_or_default();
    let usuario = get_setting(&conn, CLAVE_USUARIO).unwrap_or_default();
    if url.trim().is_empty() || usuario.trim().is_empty() {
        return Ok(None);
    }

    // Se valida al leer: una dirección guardada por una versión más vieja —o
    // editada a mano en la base— no debería llegar sin pasar por el mismo filtro
    // que cuando se la configuró.
    Connection::new(&url, &usuario).map(Some)
}

/// El estado para la ventana: si hay servidor, y cuál.
pub fn status() -> SubsonicStatus {
    match load_connection() {
        Ok(Some(conn)) => SubsonicStatus {
            configured: true,
            url: conn.base_url,
            username: conn.username,
        },
        _ => SubsonicStatus {
            configured: false,
            url: String::new(),
            username: String::new(),
        },
    }
}

/// Guarda un servidor: la dirección y el usuario en la base, la contraseña en el
/// llavero. Se usa después de que un `ping` confirmó que las credenciales
/// sirven, para no dejar guardado algo que no entra.
pub fn save_connection(conn: &Connection, password: &str) -> Result<(), String> {
    let db_path = get_database_path()?;
    let db = open_database(&db_path)?;

    // Si había otro servidor configurado, se le borra la contraseña del llavero
    // antes de escribir el nuevo: la entrada se distingue por la dirección, así
    // que cambiar de servidor dejaría la contraseña anterior huérfana ahí para
    // siempre. Un fallo al borrarla no frena el alta del servidor nuevo.
    let anterior = get_setting(&db, CLAVE_URL).unwrap_or_default();
    if !anterior.trim().is_empty() && anterior != conn.base_url {
        let _ = borrar_password(&anterior);
    }

    guardar_password(&conn.base_url, password)?;
    set_setting(&db, CLAVE_URL, &conn.base_url)?;
    set_setting(&db, CLAVE_USUARIO, &conn.username)?;
    Ok(())
}

/// Olvida el servidor: borra la contraseña del llavero y vacía la configuración.
pub fn forget() -> Result<(), String> {
    // Primero la configuración, para saber de qué entrada del llavero borrar la
    // contraseña. Si no hay nada guardado, no hay nada que olvidar.
    let url = {
        let db_path = get_database_path()?;
        let db = open_database(&db_path)?;
        let url = get_setting(&db, CLAVE_URL).unwrap_or_default();
        set_setting(&db, CLAVE_URL, "")?;
        set_setting(&db, CLAVE_USUARIO, "")?;
        url
    };

    if !url.trim().is_empty() {
        borrar_password(&url)?;
    }
    Ok(())
}

/// Arma un cliente con el servidor guardado y su contraseña del llavero.
///
/// `Ok(None)` si no hay servidor configurado: es un estado normal —todavía nadie
/// se conectó—, no un error.
pub fn connected_client() -> Result<Option<SubsonicClient>, String> {
    let Some(conn) = load_connection()? else {
        return Ok(None);
    };
    let password = cargar_password(&conn.base_url)?;
    SubsonicClient::new(conn, password).map(Some)
}

// ───────────────────────────── Llavero (Linux) ────────────────────────────────

#[cfg(target_os = "linux")]
fn entrada(base_url: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICIO_LLAVERO, &format!("subsonic@{base_url}"))
        .map_err(|error| format!("No se pudo abrir el llavero: {error}"))
}

#[cfg(target_os = "linux")]
fn guardar_password(base_url: &str, password: &str) -> Result<(), String> {
    entrada(base_url)?
        .set_password(password)
        .map_err(|error| format!("No se pudo guardar la contraseña en el llavero: {error}"))
}

#[cfg(target_os = "linux")]
fn cargar_password(base_url: &str) -> Result<Zeroizing<String>, String> {
    match entrada(base_url)?.get_password() {
        Ok(password) => Ok(Zeroizing::new(password)),
        Err(keyring::Error::NoEntry) => {
            Err("No hay una contraseña guardada para este servidor.".to_string())
        }
        Err(error) => Err(format!(
            "No se pudo leer la contraseña del llavero: {error}"
        )),
    }
}

#[cfg(target_os = "linux")]
fn borrar_password(base_url: &str) -> Result<(), String> {
    match entrada(base_url)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(format!(
            "No se pudo borrar la contraseña del llavero: {error}"
        )),
    }
}

// Sin llavero fuera de Linux: la aplicación es de escritorio Linux, pero el
// backend tiene que compilar igual en otros sistemas (y en las herramientas de
// análisis). Guardar o leer un secreto ahí es un error claro, no un silencio.
#[cfg(not(target_os = "linux"))]
fn guardar_password(_base_url: &str, _password: &str) -> Result<(), String> {
    Err("El llavero sólo está disponible en Linux.".to_string())
}

#[cfg(not(target_os = "linux"))]
fn cargar_password(_base_url: &str) -> Result<Zeroizing<String>, String> {
    Err("El llavero sólo está disponible en Linux.".to_string())
}

#[cfg(not(target_os = "linux"))]
fn borrar_password(_base_url: &str) -> Result<(), String> {
    Err("El llavero sólo está disponible en Linux.".to_string())
}
