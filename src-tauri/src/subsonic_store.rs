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
/// Qué hacer con el llavero si la escritura de ajustes falla en `save_connection`
/// después de haber (sobre)escrito la contraseña. Se separa de la E/S del llavero
/// para poder probar la decisión sin un Secret Service.
enum RecuperacionLlavero {
    /// Restaurar la contraseña anterior: mismo servidor y la había, así la
    /// configuración vieja que queda en la base sigue emparejada con su contraseña.
    Restaurar,
    /// Borrar la entrada nueva: servidor nuevo, o el mismo sin contraseña previa,
    /// que si no quedaría para una dirección que nunca llegó a guardarse.
    Borrar,
}

fn recuperacion_tras_fallo(
    mismo_servidor: bool,
    habia_password_previa: bool,
) -> RecuperacionLlavero {
    if mismo_servidor && habia_password_previa {
        RecuperacionLlavero::Restaurar
    } else {
        RecuperacionLlavero::Borrar
    }
}

pub fn save_connection(conn: &Connection, password: &str) -> Result<(), String> {
    let db_path = get_database_path()?;
    let db = open_database(&db_path)?;

    let anterior = get_setting(&db, CLAVE_URL).unwrap_or_default();
    let mismo_servidor = anterior == conn.base_url;

    // Con el mismo servidor, `guardar_password` pisa la entrada (indexada sólo por
    // la dirección), así que primero leemos la contraseña que había para poder
    // restaurarla si la escritura de ajustes falla. Si no, quedaría la contraseña
    // nueva emparejada con el usuario viejo que conservaría la base.
    let password_previa = if mismo_servidor {
        cargar_password(&conn.base_url).ok()
    } else {
        None
    };

    // El servidor se escribe **del todo** antes de tocar lo viejo: primero la
    // contraseña en el llavero, después la dirección y el usuario en una sola
    // transacción. Si se borrara la contraseña vieja primero (como antes) y algo
    // fallara después, el servidor anterior quedaría configurado pero sin su
    // contraseña, y sin forma de recuperarla.
    guardar_password(&conn.base_url, password)?;

    // Las dos claves van juntas o no van (una sola transacción): así nunca queda
    // la dirección nueva con el usuario viejo (o al revés) si la segunda escritura
    // falla.
    let escribir = || -> Result<(), String> {
        db.execute_batch("BEGIN")
            .map_err(|e| format!("No se pudo abrir la transacción: {e}"))?;
        let escritura = set_setting(&db, CLAVE_URL, &conn.base_url)
            .and_then(|()| set_setting(&db, CLAVE_USUARIO, &conn.username));
        if let Err(e) = escritura {
            let _ = db.execute_batch("ROLLBACK");
            return Err(e);
        }
        db.execute_batch("COMMIT")
            .map_err(|e| format!("No se pudo confirmar la configuración: {e}"))
    };
    if let Err(e) = escribir() {
        // Si la escritura falla, se deshace lo que pusimos en el llavero para no
        // dejar un emparejamiento a medias. Con el mismo servidor se restaura la
        // contraseña anterior (así `connected_client` sigue usando la que ya
        // funcionaba); con un servidor nuevo —o el mismo sin contraseña previa— se
        // borra la entrada nueva, que si no quedaría para una dirección sin guardar.
        match recuperacion_tras_fallo(mismo_servidor, password_previa.is_some()) {
            RecuperacionLlavero::Restaurar => {
                if let Some(previa) = &password_previa {
                    let _ = guardar_password(&conn.base_url, previa.as_str());
                }
            }
            RecuperacionLlavero::Borrar => {
                let _ = borrar_password(&conn.base_url);
            }
        }
        return Err(e);
    }

    // Recién con el servidor nuevo ya completo se borra la entrada vieja del
    // llavero, si cambió la dirección: la entrada se distingue por la dirección,
    // así que de otro modo quedaría huérfana para siempre. Que el borrado falle
    // no rompe nada —la conexión nueva ya funciona—, por eso no se propaga.
    if !anterior.trim().is_empty() && anterior != conn.base_url {
        let _ = borrar_password(&anterior);
    }
    Ok(())
}

/// Olvida el servidor: borra la contraseña del llavero y vacía la configuración.
pub fn forget() -> Result<(), String> {
    let db_path = get_database_path()?;
    let db = open_database(&db_path)?;
    let url = get_setting(&db, CLAVE_URL).unwrap_or_default();
    if url.trim().is_empty() {
        // Sin dirección no hay entrada de llavero que borrar, pero igual se vacía
        // el usuario: podría haber quedado uno suelto de un estado a medio escribir,
        // y dejarlo sería guardar un dato sin su servidor.
        set_setting(&db, CLAVE_USUARIO, "")?;
        return Ok(());
    }

    // Primero el llavero, con la dirección todavía guardada; recién después se
    // vacía la configuración. Al revés —vaciar y después borrar—, si el borrado
    // fallara, un reintento ya no sabría de qué entrada borrar la contraseña y
    // quedaría huérfana. Propagar el error con la dirección intacta deja que el
    // reintento la encuentre. Un borrado sobre una entrada inexistente es `Ok`.
    // Guardamos la contraseña antes de borrarla: si el vaciado de ajustes falla
    // después, la volvemos a poner y el estado queda consistente (configurado y
    // con contraseña) en vez de «configurado pero sin contraseña» —que `status`
    // informaría como conectado y `connected_client` no podría cargar—.
    let password_previa = cargar_password(&url).ok();
    borrar_password(&url)?;

    db.execute_batch("BEGIN")
        .map_err(|e| format!("No se pudo abrir la transacción: {e}"))?;
    let limpieza =
        set_setting(&db, CLAVE_URL, "").and_then(|()| set_setting(&db, CLAVE_USUARIO, ""));
    if let Err(e) = limpieza {
        let _ = db.execute_batch("ROLLBACK");
        // El borrado del llavero ya ocurrió; como los ajustes siguen con la
        // dirección y el usuario, restauramos la contraseña para no quedar
        // «configurado sin contraseña». El reintento volverá a borrar y vaciar.
        if let Some(previa) = &password_previa {
            let _ = guardar_password(&url, previa.as_str());
        }
        return Err(e);
    }
    db.execute_batch("COMMIT")
        .map_err(|e| format!("No se pudo confirmar el borrado de la configuración: {e}"))?;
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

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn si_falla_la_escritura_se_restaura_la_clave_solo_en_el_mismo_servidor_con_previa() {
        assert!(matches!(
            recuperacion_tras_fallo(true, true),
            RecuperacionLlavero::Restaurar
        ));
    }

    #[test]
    fn si_falla_la_escritura_se_borra_la_clave_nueva_en_los_otros_casos() {
        for (mismo, previa) in [(true, false), (false, true), (false, false)] {
            assert!(
                matches!(
                    recuperacion_tras_fallo(mismo, previa),
                    RecuperacionLlavero::Borrar
                ),
                "({mismo}, {previa}) tendría que borrar"
            );
        }
    }
}
