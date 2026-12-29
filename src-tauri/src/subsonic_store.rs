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

use std::sync::Mutex;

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

/// Un candado de proceso que serializa las operaciones que tocan el servidor
/// guardado: los escritores (`save_connection` y `forget`) y la lectura
/// compuesta de `connected_client`. Cada comando de Connect corre en su propio
/// hilo (`spawn_blocking`), así que dos peticiones concurrentes podían
/// entrelazar su ciclo leer-modificar-escribir sobre la base y el llavero: la
/// limpieza vieja de una —que borra la entrada del servidor anterior, indexada
/// sólo por la dirección— llegaba a correr después de que la otra ya había vuelto
/// a guardar ese mismo servidor, y le borraba la contraseña nueva. Serializadas,
/// cada operación corre entera —incluida su limpieza— antes de que empiece la
/// siguiente, así que ninguna limpieza queda desactualizada (#109). Bajo el mismo
/// candado, las dos lecturas de `connected_client` ven un estado coherente, sin
/// que una escritura se cuele entre la base y el llavero (#114).
static CANDADO_STORE: Mutex<()> = Mutex::new(());

/// Corre `trabajo` con el candado del store tomado. Tolera el envenenamiento: si
/// una operación anterior entró en pánico, recupera el guard igual —cada
/// operación relee el estado desde cero, así que no hay un invariante en memoria
/// que proteger— en vez de propagar el `PoisonError`.
fn con_candado_de_store<T>(trabajo: impl FnOnce() -> T) -> T {
    let _guard = CANDADO_STORE
        .lock()
        .unwrap_or_else(|envenenado| envenenado.into_inner());
    trabajo()
}

/// Serializada bajo [`CANDADO_STORE`] para que su limpieza final no pise la
/// contraseña de otra escritura concurrente (#109).
pub fn save_connection(conn: &Connection, password: &str) -> Result<(), String> {
    con_candado_de_store(|| guardar_conexion(conn, password))
}

fn guardar_conexion(conn: &Connection, password: &str) -> Result<(), String> {
    let db_path = get_database_path()?;
    let db = open_database(&db_path)?;

    let anterior = get_setting(&db, CLAVE_URL).unwrap_or_default();
    let mismo_servidor = anterior == conn.base_url;

    // Con el mismo servidor, `guardar_password` pisa la entrada (indexada sólo por
    // la dirección), así que primero leemos la contraseña que había para poder
    // restaurarla si la escritura de ajustes falla. `leer_password_si_hay` distingue
    // «no hay» (sigue, con `None`) de un error real de lectura: en ese caso `?`
    // aborta **antes** de pisar nada, para no perder la contraseña que no se pudo leer.
    let password_previa = if mismo_servidor {
        leer_password_si_hay(&conn.base_url)?
    } else {
        None
    };

    // El servidor se escribe **del todo** antes de tocar lo viejo: primero la
    // contraseña en el llavero, después la dirección y el usuario en una sola
    // transacción. Si se borrara la contraseña vieja primero (como antes) y algo
    // fallara después, el servidor anterior quedaría configurado pero sin su
    // contraseña, y sin forma de recuperarla.
    guardar_password(&conn.base_url, password)?;

    // La dirección, el usuario y el apagado del consentimiento remoto van juntos o
    // no van (una sola transacción): así nunca queda la dirección nueva con el
    // usuario viejo (o al revés), ni el servidor nuevo con el consentimiento viejo,
    // si una escritura falla.
    if let Err(e) = escribir_configuracion(&db, &conn.base_url, &conn.username) {
        // Si la escritura falla, se deshace lo que pusimos en el llavero para no
        // dejar un emparejamiento a medias. Con el mismo servidor se restaura la
        // contraseña anterior (así `connected_client` sigue usando la que ya
        // funcionaba); con un servidor nuevo —o el mismo sin contraseña previa— se
        // borra la entrada nueva, que si no quedaría para una dirección sin guardar.
        match recuperacion_tras_fallo(mismo_servidor, password_previa.is_some()) {
            RecuperacionLlavero::Restaurar => {
                if let Some(previa) = &password_previa {
                    if let Err(restaurar_err) = guardar_password(&conn.base_url, previa.as_str()) {
                        // Doble fallo: la escritura falló y encima no se pudo volver
                        // a poner la contraseña anterior. Lo decimos en vez de tragar
                        // el error, porque el servidor queda con un emparejamiento
                        // incorrecto hasta reconfigurarlo.
                        return Err(format!(
                            "{e}. Además, no se pudo restaurar la contraseña anterior \
                             ({restaurar_err}); reconfigurá el servidor."
                        ));
                    }
                }
            }
            RecuperacionLlavero::Borrar => {
                if let Err(borrar_err) = borrar_password(&conn.base_url) {
                    // Con el mismo servidor sin contraseña previa, la nueva ya se
                    // escribió y ahora no se pudo quitar: queda emparejada con el
                    // usuario viejo que conservó la base. Lo decimos para que se
                    // reconfigure. Con un servidor nuevo, en cambio, la entrada que
                    // no se pudo borrar es sólo una huérfana de una dirección sin
                    // guardar (la conexión activa sigue intacta): ahí no se propaga,
                    // se devuelve el error de la transacción tal cual.
                    if mismo_servidor {
                        return Err(format!(
                            "{e}. Además, no se pudo quitar la contraseña nueva \
                             ({borrar_err}); reconfigurá el servidor."
                        ));
                    }
                }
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
/// Serializada bajo [`CANDADO_STORE`], como `save_connection`, para no entrelazar
/// su ciclo leer-modificar-escribir con el de una conexión concurrente (#109).
pub fn forget() -> Result<(), String> {
    con_candado_de_store(olvidar)
}

/// Los ajustes que `olvidar` deja en cero al desconectar el servidor.
///
/// La dirección y el usuario —que es olvidar el servidor— y, con ellos, el
/// consentimiento de scrobbling remoto: sigue a la conexión, así que desconectar
/// el servidor vuelve ese permiso al default seguro de #110, y el próximo que se
/// conecte no lo hereda (#119). Se arma como lista para poder fijar la regla con
/// una prueba sin una base.
fn ajustes_tras_olvidar() -> [(&'static str, &'static str); 3] {
    [
        (CLAVE_URL, ""),
        (CLAVE_USUARIO, ""),
        (crate::lastfm::CLAVE_SCROBBLE_REMOTO, "0"),
    ]
}

/// Vacía la configuración del servidor —y apaga el consentimiento remoto— en una
/// sola transacción, para que nunca quede medio aplicado.
///
/// Separada de la E/S del llavero de [`olvidar`] para poder probarla contra una
/// base de verdad sin un Secret Service, como `recuperacion_tras_fallo` lo es
/// para la recuperación. Toda la transacción en un bloque para poder restaurar la
/// contraseña ante **cualquier** fallo (BEGIN, escritura o COMMIT), no sólo el de
/// la escritura: si no, un fallo de BEGIN/COMMIT dejaría el servidor «configurado
/// pero sin contraseña» —que `status` informaría como conectado y
/// `connected_client` no podría cargar—.
/// Escribe la configuración del servidor —y apaga el consentimiento de scrobbling
/// remoto— en una sola transacción.
///
/// El reset va con el guardado porque el consentimiento sigue a la conexión:
/// conectar un servidor —incluso el primero, con el toggle ya prendido sin ningún
/// servidor— exige un opt-in nuevo *después* de la conexión, así que una
/// biblioteca recién conectada no hereda un «sí» dado antes de que existiera
/// (#119). En la misma transacción para que, si el reset falla, se deshaga también
/// el cambio de servidor. Separada de la E/S del llavero de [`guardar_conexion`]
/// para poder probarla contra una base de verdad sin un Secret Service.
fn escribir_configuracion(
    db: &rusqlite::Connection,
    base_url: &str,
    username: &str,
) -> Result<(), String> {
    db.execute_batch("BEGIN")
        .map_err(|e| format!("No se pudo abrir la transacción: {e}"))?;
    let escritura = set_setting(db, CLAVE_URL, base_url)
        .and_then(|()| set_setting(db, CLAVE_USUARIO, username))
        .and_then(|()| set_setting(db, crate::lastfm::CLAVE_SCROBBLE_REMOTO, "0"));
    if let Err(e) = escritura {
        let _ = db.execute_batch("ROLLBACK");
        return Err(e);
    }
    db.execute_batch("COMMIT")
        .map_err(|e| format!("No se pudo confirmar la configuración: {e}"))
}

fn limpiar_configuracion(db: &rusqlite::Connection) -> Result<(), String> {
    db.execute_batch("BEGIN")
        .map_err(|e| format!("No se pudo abrir la transacción: {e}"))?;
    let mut limpieza = Ok(());
    for (clave, valor) in ajustes_tras_olvidar() {
        limpieza = limpieza.and_then(|()| set_setting(db, clave, valor));
    }
    if let Err(e) = limpieza {
        let _ = db.execute_batch("ROLLBACK");
        return Err(e);
    }
    db.execute_batch("COMMIT")
        .map_err(|e| format!("No se pudo confirmar el borrado de la configuración: {e}"))
}

fn olvidar() -> Result<(), String> {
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
    // quedaría huérfana. Un borrado sobre una entrada inexistente es `Ok`.
    //
    // Leemos la contraseña antes de borrarla, como red de seguridad: si el vaciado
    // de ajustes falla, la restauramos. Es best-effort a propósito —un error de
    // lectura no debe bloquear la desconexión—, así que un fallo de lectura deja
    // `None` y seguimos igual.
    let password_previa = leer_password_si_hay(&url).ok().flatten();
    borrar_password(&url)?;

    if let Err(e) = limpiar_configuracion(&db) {
        if let Some(previa) = &password_previa {
            if let Err(restaurar_err) = guardar_password(&url, previa.as_str()) {
                return Err(format!(
                    "{e}. Además, no se pudo restaurar la contraseña ({restaurar_err})."
                ));
            }
        }
        return Err(e);
    }
    Ok(())
}

/// Arma un cliente con el servidor guardado y su contraseña del llavero.
///
/// `Ok(None)` si no hay servidor configurado: es un estado normal —todavía nadie
/// se conectó—, no un error.
///
/// Las dos lecturas —la dirección y el usuario de la base, y después la contraseña
/// del llavero— van juntas bajo [`CANDADO_STORE`], el mismo candado que serializa
/// a los escritores, para tomar un estado coherente. Sin él, un `save_connection`
/// o un `forget` concurrente se colaba entre ambas: al cambiar de servidor, el
/// guardado borraba la entrada del anterior tras su COMMIT y la lectura caía en un
/// «no hay contraseña» espurio; con el mismo servidor, el guardado escribía la
/// contraseña nueva antes de su COMMIT y la lectura emparejaba el usuario viejo
/// con la credencial nueva (#114).
pub fn connected_client() -> Result<Option<SubsonicClient>, String> {
    cliente_coherente(load_connection, cargar_password)
}

/// El núcleo de `connected_client`, con las dos lecturas inyectables para poder
/// probar la serialización sin una base ni un llavero reales (como
/// `recuperacion_tras_fallo` lo es para la recuperación). Toma [`CANDADO_STORE`] y
/// hace las dos lecturas adentro, así ninguna escritura serializada se intercala
/// entre leer la dirección y el usuario (de la base) y leer la contraseña (del
/// llavero): o las dos ven el estado de antes de la escritura, o las dos el de
/// después, nunca una mezcla (#114).
fn cliente_coherente(
    leer_conexion: impl FnOnce() -> Result<Option<Connection>, String>,
    leer_password: impl FnOnce(&str) -> Result<Zeroizing<String>, String>,
) -> Result<Option<SubsonicClient>, String> {
    con_candado_de_store(|| {
        let Some(conn) = leer_conexion()? else {
            return Ok(None);
        };
        let password = leer_password(&conn.base_url)?;
        SubsonicClient::new(conn, password).map(Some)
    })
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

/// La contraseña guardada, o `None` si no hay ninguna entrada.
///
/// A diferencia de `cargar_password`, distingue «no hay» (`Ok(None)`) de un error
/// real del llavero (`Err`): así quien va a pisar la entrada puede abortar antes
/// si no pudo leer la que había, en vez de perderla.
#[cfg(target_os = "linux")]
fn leer_password_si_hay(base_url: &str) -> Result<Option<Zeroizing<String>>, String> {
    match entrada(base_url)?.get_password() {
        Ok(password) => Ok(Some(Zeroizing::new(password))),
        Err(keyring::Error::NoEntry) => Ok(None),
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
fn leer_password_si_hay(_base_url: &str) -> Result<Option<Zeroizing<String>>, String> {
    Ok(None)
}

#[cfg(not(target_os = "linux"))]
fn borrar_password(_base_url: &str) -> Result<(), String> {
    Err("El llavero sólo está disponible en Linux.".to_string())
}

#[cfg(test)]
mod pruebas {
    use super::*;

    /// `CANDADO_STORE` es un estático del proceso y `cargo test` corre las pruebas
    /// en paralelo: una prueba que sostiene el candado haría pasar en falso a otra
    /// que afirma si está tomado o libre. Las que lo miran se serializan acá.
    static SERIE: Mutex<()> = Mutex::new(());

    fn en_serie() -> std::sync::MutexGuard<'static, ()> {
        SERIE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// #119: olvidar el servidor apaga también el consentimiento remoto.
    #[test]
    fn olvidar_el_servidor_apaga_el_scrobbling_remoto_y_vacia_url_y_usuario() {
        let ajustes = ajustes_tras_olvidar();
        assert!(ajustes.contains(&(crate::lastfm::CLAVE_SCROBBLE_REMOTO, "0")));
        assert!(ajustes.contains(&(CLAVE_URL, "")));
        assert!(ajustes.contains(&(CLAVE_USUARIO, "")));
    }

    /// #119: conectar un servidor también apaga el consentimiento remoto, aunque
    /// nunca se haya desconectado el anterior (o sea el mismo servidor).
    #[test]
    fn conectar_un_servidor_guarda_la_configuracion_y_apaga_el_scrobbling_remoto() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = open_database(&dir.path().join("resonance.db")).expect("open");
        set_setting(&db, crate::lastfm::CLAVE_SCROBBLE_REMOTO, "1").unwrap();

        escribir_configuracion(&db, "http://servidor.test", "usuario").expect("escribir");

        assert_eq!(
            get_setting(&db, CLAVE_URL).as_deref(),
            Some("http://servidor.test")
        );
        assert_eq!(get_setting(&db, CLAVE_USUARIO).as_deref(), Some("usuario"));
        assert_eq!(
            get_setting(&db, crate::lastfm::CLAVE_SCROBBLE_REMOTO).as_deref(),
            Some("0")
        );
    }

    #[test]
    fn limpiar_la_configuracion_deja_vacio_el_servidor_y_apagado_el_scrobbling_remoto() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = open_database(&dir.path().join("resonance.db")).expect("open");
        set_setting(&db, CLAVE_URL, "http://nas").unwrap();
        set_setting(&db, CLAVE_USUARIO, "ana").unwrap();
        set_setting(&db, crate::lastfm::CLAVE_SCROBBLE_REMOTO, "1").unwrap();

        limpiar_configuracion(&db).expect("limpiar");

        assert_eq!(get_setting(&db, CLAVE_URL).as_deref(), Some(""));
        assert_eq!(get_setting(&db, CLAVE_USUARIO).as_deref(), Some(""));
        assert_eq!(
            get_setting(&db, crate::lastfm::CLAVE_SCROBBLE_REMOTO).as_deref(),
            Some("0")
        );
    }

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

    #[test]
    fn una_operacion_del_store_mantiene_el_candado_tomado() {
        let _serie = en_serie();
        use std::sync::mpsc;
        use std::sync::TryLockError;

        let (tx_handshake, rx_handshake) = mpsc::channel::<()>();
        let (tx_release, rx_release) = mpsc::channel::<()>();

        let trabajador = std::thread::spawn(move || {
            con_candado_de_store(|| {
                // "Ya tengo el candado."
                tx_handshake.send(()).unwrap();
                // Me quedo adentro hasta que me liberen.
                rx_release.recv().unwrap();
            });
        });

        // Esperamos a que el trabajador tenga el candado tomado.
        rx_handshake.recv().unwrap();

        // Con una operación en curso, el candado tiene que estar ocupado: cualquier
        // otra operación se bloquearía. Sin el candado (pass-through) estaría libre
        // y daría `Ok`. Se afirma `WouldBlock` en concreto, no sólo `is_err()`, para
        // que el envenenamiento que deja la prueba del pánico (si corre antes) no la
        // haga pasar en falso: libre pero envenenado daría `Poisoned`.
        assert!(
            matches!(CANDADO_STORE.try_lock(), Err(TryLockError::WouldBlock)),
            "con una operación en curso, el candado del store tiene que estar tomado; \
             si no, dos operaciones pueden entrelazar su limpieza y pisar la contraseña (#109)"
        );

        tx_release.send(()).unwrap();
        trabajador.join().unwrap();
    }

    #[test]
    fn el_candado_del_store_sigue_andando_tras_un_panico() {
        let _serie = en_serie();
        let _ = std::thread::spawn(|| con_candado_de_store(|| panic!("pánico a propósito"))).join();
        assert_eq!(con_candado_de_store(|| 7), 7);
    }

    #[test]
    fn la_lectura_compuesta_de_connected_client_va_bajo_el_candado_del_store() {
        let _serie = en_serie();
        use std::sync::TryLockError;

        // Se captura el estado del candado en el punto exacto entre las dos
        // lecturas (la base y el llavero), sin hilos ni esperas. Con el candado
        // tomado da `WouldBlock`; sin él (pass-through) daría `Ok`. Se afirma
        // `WouldBlock` en concreto para que un envenenamiento previo (`Poisoned`)
        // no la haga pasar en falso.
        let mut entre_lecturas = None;
        let resultado = cliente_coherente(
            || Ok(Some(Connection::new("http://host.test", "usuario")?)),
            |_| {
                entre_lecturas = Some(CANDADO_STORE.try_lock().map(|_| ()));
                Ok(Zeroizing::new("clave".to_string()))
            },
        );

        assert!(
            matches!(resultado, Ok(Some(_))),
            "la lectura coherente tendría que armar el cliente"
        );
        assert!(
            matches!(entre_lecturas, Some(Err(TryLockError::WouldBlock))),
            "entre leer la base y leer el llavero el candado del store tiene que \
             estar tomado; si no, un guardado se cuela y da un «no hay contraseña» \
             espurio o una credencial emparejada con el usuario viejo (#114)"
        );
    }

    #[test]
    fn la_lectura_de_la_base_tambien_corre_bajo_el_candado_y_se_libera_al_terminar() {
        let _serie = en_serie();
        use std::sync::TryLockError;

        let mut durante_la_base = None;
        let resultado = cliente_coherente(
            || {
                durante_la_base = Some(CANDADO_STORE.try_lock().map(|_| ()));
                Ok(None)
            },
            |_| panic!("sin servidor guardado no se lee el llavero"),
        );

        assert!(matches!(resultado, Ok(None)));
        assert!(matches!(
            durante_la_base,
            Some(Err(TryLockError::WouldBlock))
        ));
        // Terminada la lectura, el candado vuelve a estar disponible.
        assert_eq!(con_candado_de_store(|| 1), 1);
    }

    #[test]
    fn si_falla_el_llavero_la_lectura_coherente_devuelve_el_error_y_libera_el_candado() {
        let _serie = en_serie();
        let resultado = cliente_coherente(
            || Ok(Some(Connection::new("http://host.test", "usuario")?)),
            |_| Err("No hay una contraseña guardada para este servidor.".to_string()),
        );

        assert!(matches!(
            resultado,
            Err(ref e) if e == "No hay una contraseña guardada para este servidor."
        ));
        assert_eq!(con_candado_de_store(|| 2), 2);
    }
}
