//! Lo que estás escuchando, en tu perfil de Last.fm.
//!
//! **Apagado salvo que alguien lo encienda.** Hacen falta dos cosas: una clave
//! de API propia —como el identificador de Discord, por lo mismo: este
//! repositorio es público y una clave compilada adentro la tiene cualquiera— y
//! una vuelta de autorización en el navegador. Sin las dos, esto no existe: no
//! habla, no avisa y no se ve.
//!
//! **Cuándo cuenta una escucha** no se decide acá. Lo decide
//! [`crate::historial`], que ya lleva esa cuenta para la biblioteca local con
//! **la misma regla que usa Last.fm** —la mitad del tema o cuatro minutos, lo
//! que pase primero, nunca por debajo de treinta segundos—. Que fuera la misma
//! regla era el motivo de escribirla así.
//!
//! **Que falle no se le cuenta a nadie.** Un scrobble que no sale es una línea
//! en el diario. La red se cae, Last.fm se cae, y nada de eso puede cortar la
//! música ni aparecer en la cara de quien está escuchando.
//!
//! La red es bloqueante y el hilo de audio llama a esto dos veces por segundo,
//! así que —igual que con Discord— el que habla es un hilo propio y se le deja
//! el mensaje en un canal.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use md5::{Digest, Md5};
use serde::Deserialize;

use crate::audio::{ALBUM_DESCONOCIDO, ARTISTA_DESCONOCIDO, TITULO_DESCONOCIDO};

/// Dónde se le habla a la API.
const RAIZ: &str = "https://ws.audioscrobbler.com/2.0/";

/// La página donde la persona autoriza la aplicación.
pub const PAGINA_DE_AUTORIZACION: &str = "https://www.last.fm/api/auth/";

/// Cuánto se espera a la red antes de darlo por perdido.
///
/// Hay un hilo solo atendiendo la cola: sin tope, una conexión colgada deja sin
/// mandar todo lo que venga atrás.
const ESPERA_DE_RED: Duration = Duration::from_secs(10);

/// Dónde queda la sesión, en la tabla `settings` de la base.
const CLAVE_DE_SESION: &str = "lastfm_session_key";
const CLAVE_DE_USUARIO: &str = "lastfm_username";

/// Si las escuchas de fuentes remotas también se publican, en la misma tabla.
///
/// `pub(crate)` porque el consentimiento sigue a la conexión: al olvidar el
/// servidor (`subsonic_store`) hay que apagarlo también, en la misma transacción
/// que vacía la configuración (#119).
pub(crate) const CLAVE_SCROBBLE_REMOTO: &str = "lastfm_scrobble_remote";

/// El prefijo de una ruta de reproducción remota.
///
/// Es el `public_id` que el backend le arma a una pista de servidor
/// (`subsonic:<fuente>:<id>`); un archivo local es, en cambio, una ruta del
/// sistema. Es el mismo prefijo con que la ventana reconoce lo mismo
/// (`REMOTE_PATH_PREFIX`, en `playerQueue.ts`): si cambia uno, cambia el otro.
const PREFIJO_FUENTE_REMOTA: &str = "subsonic:";

/// Una escucha, lista para mandar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Escucha {
    pub artista: String,
    pub titulo: String,
    /// Sin álbum si las etiquetas no lo dicen: mejor un hueco que «Unknown
    /// Album» escrito en el perfil para siempre.
    pub album: Option<String>,
    pub duracion_segundos: u64,
    /// Cuándo empezó a sonar, en segundos desde la época, que es como Last.fm
    /// lo pide.
    pub momento: i64,
}

/// La sesión que devuelve la autorización. No vence, así que se guarda y listo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sesion {
    pub clave: String,
    pub usuario: String,
}

/// Lo que hay que saber para dibujar —o no dibujar— la sección de ajustes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Estado {
    /// Si hay clave de API. Sin esto no se muestra nada.
    pub configurado: bool,
    /// Con quién está vinculado, si lo está.
    pub usuario: Option<String>,
    /// Si las escuchas de fuentes remotas —un servidor Subsonic— también se
    /// publican. Apagado por omisión: conectar una biblioteca remota no empieza
    /// a escribir en el perfil de nadie sin que lo pidan.
    pub scrobble_remoto: bool,
}

/// Qué escucha se puede mandar, y cuál no.
///
/// Devuelve `None` para lo que no tiene sentido publicar. Un perfil lleno de
/// «Unknown Artist» es peor que un hueco: no dice nada de lo que alguien
/// escuchó y ensucia sus estadísticas para siempre, porque un scrobble no se
/// borra solo.
pub fn escucha_publicable(
    artista: &str,
    titulo: &str,
    album: &str,
    duracion_segundos: u64,
    momento: i64,
) -> Option<Escucha> {
    let artista = utilizable(artista, ARTISTA_DESCONOCIDO)?;
    let titulo = utilizable(titulo, TITULO_DESCONOCIDO)?;

    Some(Escucha {
        artista,
        titulo,
        album: utilizable(album, ALBUM_DESCONOCIDO),
        duracion_segundos,
        momento,
    })
}

/// Un campo que sirve para mandar: ni vacío, ni el relleno de «no se sabe».
fn utilizable(valor: &str, relleno: &str) -> Option<String> {
    let valor = valor.trim();
    if valor.is_empty() || valor.eq_ignore_ascii_case(relleno) {
        return None;
    }

    Some(valor.to_string())
}

/// Si lo que suena viene de una fuente remota —un servidor de música— y no de un
/// archivo local de la biblioteca.
pub fn es_fuente_remota(path: &str) -> bool {
    path.starts_with(PREFIJO_FUENTE_REMOTA)
}

/// Si una escucha se puede publicar en Last.fm según su fuente.
///
/// Las locales, siempre: son la biblioteca que la persona armó, tema por tema.
/// Las remotas, sólo si alguien lo habilitó a propósito —una biblioteca Subsonic
/// recién conectada no empieza a escribir en el perfil de Last.fm sin que lo
/// pidan—. Era lo que faltaba: las remotas entran al mismo snapshot de
/// reproducción que las locales, y hasta acá el suscriptor no las distinguía.
///
/// Se decide en el **momento de mandar**, en el hilo que habla con la API, no al
/// encolar: una escucha remota ya encolada no debe salir si entre medio alguien
/// apagó el ajuste. La fuente viaja con el mensaje (`es_remota`), y el `Escucha`
/// no la lleva porque no distingue por título ni artista.
///
/// `remotas_habilitadas` es perezoso a propósito: para una escucha local no se
/// lo consulta, así que lo de siempre no toca la base por esto.
pub fn fuente_publicable(es_remota: bool, remotas_habilitadas: impl FnOnce() -> bool) -> bool {
    !es_remota || remotas_habilitadas()
}

/// La firma que Last.fm pide en cada llamada.
///
/// Es el md5 de todos los parámetros —clave y valor pegados, **ordenados por
/// clave**— con el secreto al final. No es una decisión de seguridad nuestra:
/// es lo que la API pide, y de ahí sale el único md5 de este programa.
///
/// `format` queda afuera de la firma, que es por qué no entra nunca a este
/// mapa: se agrega recién al armar el pedido.
pub fn firmar(parametros: &BTreeMap<&str, String>, secreto: &str) -> String {
    let mut crudo = String::new();
    for (clave, valor) in parametros {
        crudo.push_str(clave);
        crudo.push_str(valor);
    }
    crudo.push_str(secreto);

    a_hexadecimal(&Md5::digest(crudo.as_bytes()))
}

/// Los bytes en minúscula, que es como Last.fm espera la firma.
pub fn a_hexadecimal(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut texto, byte| {
        use std::fmt::Write;
        let _ = write!(texto, "{byte:02x}");
        texto
    })
}

/// Las claves de la API, que son de cada instalación.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claves {
    pub api_key: String,
    pub secreto: String,
}

#[derive(Deserialize)]
struct ConfigDeVasak {
    resonance: Option<ConfigDeResonance>,
}

#[derive(Deserialize)]
struct ConfigDeResonance {
    lastfm_api_key: Option<String>,
    lastfm_api_secret: Option<String>,
}

/// Las claves de la instalación, o nada.
///
/// Primero el entorno, que es lo que sirve para probar sin tocar la
/// configuración; después `~/.config/vasak/vasak.conf`. **No hay ninguna
/// compilada adentro**: este repositorio es público, así que una clave metida
/// en el binario la saca cualquiera del paquete y queda a nombre nuestro lo que
/// haga con ella. Es la misma decisión que con el identificador de Discord.
fn claves() -> Option<Claves> {
    let del_entorno = |nombre: &str| {
        std::env::var(nombre)
            .ok()
            .map(|valor| valor.trim().to_string())
            .filter(|valor| !valor.is_empty())
    };

    if let (Some(api_key), Some(secreto)) = (
        del_entorno("VASAK_LASTFM_API_KEY"),
        del_entorno("VASAK_LASTFM_API_SECRET"),
    ) {
        return Some(Claves { api_key, secreto });
    }

    let ruta = dirs_config()?.join("vasak").join("vasak.conf");
    let contenido = std::fs::read_to_string(ruta).ok()?;
    let config: ConfigDeVasak = serde_json::from_str(&contenido).ok()?;
    let resonance = config.resonance?;

    claves_de(
        resonance.lastfm_api_key.as_deref(),
        resonance.lastfm_api_secret.as_deref(),
    )
}

/// La misma decisión sin leer nada, para poder probarla.
///
/// Hacen falta **las dos**: con clave y sin secreto no se puede firmar ninguna
/// llamada, así que media configuración es lo mismo que ninguna, y decirlo acá
/// evita que el error aparezca recién al intentar vincular.
fn claves_de(api_key: Option<&str>, secreto: Option<&str>) -> Option<Claves> {
    let limpiar = |valor: Option<&str>| {
        valor
            .map(|valor| valor.trim().to_string())
            .filter(|valor| !valor.is_empty())
    };

    Some(Claves {
        api_key: limpiar(api_key)?,
        secreto: limpiar(secreto)?,
    })
}

fn dirs_config() -> Option<PathBuf> {
    dirs::config_dir().filter(|base| base.is_absolute())
}

/// La sesión guardada, si alguna vez se autorizó.
///
/// Vacío es no vinculado: desvincular deja las filas puestas con la cadena
/// vacía en vez de borrarlas, y una sesión vacía no sirve para firmar nada.
fn sesion_guardada() -> Option<Sesion> {
    let db_path = crate::db::get_database_path().ok()?;
    let conn = crate::db::open_database(&db_path).ok()?;

    let leer = |clave: &str| {
        crate::db::get_setting(&conn, clave)
            .map(|valor| valor.trim().to_string())
            .filter(|valor| !valor.is_empty())
    };

    Some(Sesion {
        clave: leer(CLAVE_DE_SESION)?,
        usuario: leer(CLAVE_DE_USUARIO)?,
    })
}

/// Los ajustes que deja una (des)vinculación de Last.fm.
///
/// Al vincular (`Some`) se escriben la clave de sesión y el usuario. Al
/// desvincular (`None`) se vacían las dos —y no se borra la fila: `get_setting`
/// no distingue una ausente de una vacía, y una cadena vacía no vincula nada— y,
/// **además**, se apaga el consentimiento de scrobbling remoto: estaba atado a la
/// cuenta vinculada, y vincular otra no debe heredarlo. El permiso sigue a la
/// conexión, y desvincular lo vuelve al default seguro de #110 (#119).
///
/// Se arma como lista para poder probar la regla sin una base; `guardar_sesion`
/// la aplica en una sola transacción.
fn ajustes_de_sesion(sesion: Option<&Sesion>) -> Vec<(&'static str, String)> {
    match sesion {
        Some(sesion) => vec![
            (CLAVE_DE_SESION, sesion.clave.clone()),
            (CLAVE_DE_USUARIO, sesion.usuario.clone()),
        ],
        None => vec![
            (CLAVE_DE_SESION, String::new()),
            (CLAVE_DE_USUARIO, String::new()),
            (CLAVE_SCROBBLE_REMOTO, "0".to_string()),
        ],
    }
}

/// Las filas de la sesión —y, al desvincular, el consentimiento remoto— juntas o
/// ninguna.
///
/// En una transacción porque son una sola cosa: con la clave escrita y el
/// nombre no, queda una sesión a medias en la base. Leerla no rompe —hace falta
/// que las dos tengan algo—, pero al desvincular dejaría la clave de sesión
/// borrada y el nombre de usuario puesto, que es basura que nadie va a limpiar.
/// El apagado del scrobbling remoto al desvincular (ver [`ajustes_de_sesion`]) va
/// en la misma transacción para que el permiso nunca sobreviva a la cuenta.
fn guardar_sesion(sesion: Option<&Sesion>) -> Result<(), String> {
    let db_path = crate::db::get_database_path()?;
    let mut conn = crate::db::open_database(&db_path)?;

    let transaccion = conn
        .transaction()
        .map_err(|error| format!("No se pudo abrir la transacción: {error}"))?;

    for (clave, valor) in ajustes_de_sesion(sesion) {
        crate::db::set_setting(&transaccion, clave, &valor)?;
    }

    transaccion
        .commit()
        .map_err(|error| format!("No se pudo guardar la sesión de Last.fm: {error}"))
}

/// Si está habilitado publicar las escuchas de fuentes remotas.
///
/// Apagado salvo que la fila exista y esté encendida: es el lado seguro.
/// Conectar una biblioteca remota no debería empezar a scrobblear sin un pedido
/// explícito, y un problema para leer la base tampoco debería encenderlo solo.
fn scrobble_remoto_habilitado() -> bool {
    let Ok(db_path) = crate::db::get_database_path() else {
        return false;
    };
    let Ok(conn) = crate::db::open_database(&db_path) else {
        return false;
    };

    scrobble_remoto_de(crate::db::get_setting(&conn, CLAVE_SCROBBLE_REMOTO).as_deref())
}

/// La lectura del valor guardado, sin tocar la base, para poder probarla.
///
/// Sólo `"1"` enciende: cualquier otra cosa —ausente, vacío, `"0"`, basura—
/// deja el scrobbling remoto apagado, que es el lado seguro.
pub fn scrobble_remoto_de(valor: Option<&str>) -> bool {
    matches!(valor.map(str::trim), Some("1"))
}

/// Enciende o apaga el scrobbling de las fuentes remotas.
pub fn set_scrobble_remoto(habilitado: bool) -> Result<(), String> {
    let db_path = crate::db::get_database_path()?;
    let conn = crate::db::open_database(&db_path)?;

    crate::db::set_setting(
        &conn,
        CLAVE_SCROBBLE_REMOTO,
        if habilitado { "1" } else { "0" },
    )
}

/// El que habla con la API.
struct Cliente {
    claves: Claves,
    http: reqwest::blocking::Client,
}

#[derive(Deserialize)]
struct ErrorDeLastfm {
    error: i64,
    message: String,
}

impl Cliente {
    fn nuevo(claves: Claves) -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder()
            .timeout(ESPERA_DE_RED)
            .build()
            .map_err(|error| format!("No se pudo armar el cliente HTTP: {error}"))?;

        Ok(Self { claves, http })
    }

    /// Una llamada firmada.
    ///
    /// `metodo` y `api_key` los pone esto, así que quien llama sólo trae lo
    /// suyo. Los de escritura van por POST porque es lo que la API pide; los de
    /// lectura, por GET.
    fn llamar(
        &self,
        metodo: &str,
        mut parametros: BTreeMap<&str, String>,
        escribe: bool,
    ) -> Result<serde_json::Value, String> {
        parametros.insert("method", metodo.to_string());
        parametros.insert("api_key", self.claves.api_key.clone());

        let firma = firmar(&parametros, &self.claves.secreto);
        parametros.insert("api_sig", firma);
        // Después de firmar: `format` no entra en la firma.
        parametros.insert("format", "json".to_string());

        let pedido = if escribe {
            self.http.post(RAIZ).form(&parametros)
        } else {
            self.http.get(RAIZ).query(&parametros)
        };

        let respuesta = pedido
            .send()
            .map_err(|error| format!("no se pudo llegar a Last.fm: {error}"))?;

        let cuerpo: serde_json::Value = respuesta
            .json()
            .map_err(|error| format!("Last.fm contestó algo que no se entiende: {error}"))?;

        // Un error de la API viene con código 200 y el problema adentro del
        // cuerpo, así que mirar el estado HTTP no alcanza.
        if let Ok(fallo) = serde_json::from_value::<ErrorDeLastfm>(cuerpo.clone()) {
            return Err(format!(
                "Last.fm rechazó la llamada ({}): {}",
                fallo.error, fallo.message
            ));
        }

        Ok(cuerpo)
    }

    /// Pide un token para que alguien lo autorice en el navegador.
    fn pedir_token(&self) -> Result<String, String> {
        let cuerpo = self.llamar("auth.getToken", BTreeMap::new(), false)?;

        cuerpo
            .get("token")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "Last.fm no devolvió ningún token".to_string())
    }

    /// Cambia un token ya autorizado por la sesión, que no vence.
    fn pedir_sesion(&self, token: &str) -> Result<Sesion, String> {
        let mut parametros = BTreeMap::new();
        parametros.insert("token", token.to_string());

        let cuerpo = self.llamar("auth.getSession", parametros, false)?;
        let sesion = cuerpo
            .get("session")
            .ok_or_else(|| "Last.fm no devolvió ninguna sesión".to_string())?;

        let leer = |campo: &str| {
            sesion
                .get(campo)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("la sesión de Last.fm no trae «{campo}»"))
        };

        Ok(Sesion {
            clave: leer("key")?,
            usuario: leer("name")?,
        })
    }

    fn ahora_suena(&self, escucha: &Escucha, sesion: &Sesion) -> Result<(), String> {
        self.llamar(
            "track.updateNowPlaying",
            parametros_de(escucha, sesion, false),
            true,
        )
        .map(|_| ())
    }

    fn scrobble(&self, escucha: &Escucha, sesion: &Sesion) -> Result<(), String> {
        self.llamar("track.scrobble", parametros_de(escucha, sesion, true), true)
            .map(|_| ())
    }
}

/// Los parámetros de una escucha.
///
/// `timestamp` sólo va en el scrobble: en «esto está sonando» no existe, y
/// mandarlo igual haría que la firma no cierre.
fn parametros_de(
    escucha: &Escucha,
    sesion: &Sesion,
    con_momento: bool,
) -> BTreeMap<&'static str, String> {
    let mut parametros = BTreeMap::new();
    parametros.insert("artist", escucha.artista.clone());
    parametros.insert("track", escucha.titulo.clone());
    parametros.insert("sk", sesion.clave.clone());

    if let Some(album) = &escucha.album {
        parametros.insert("album", album.clone());
    }

    if escucha.duracion_segundos > 0 {
        parametros.insert("duration", escucha.duracion_segundos.to_string());
    }

    if con_momento {
        parametros.insert("timestamp", escucha.momento.to_string());
    }

    parametros
}

/// Cuándo empezó a sonar lo que va por el segundo `posicion`.
///
/// Last.fm quiere el momento en que **arrancó** el tema, no aquél en que se
/// alcanzó el umbral. Mandar el segundo deja el historial ordenado por cuándo
/// se terminó de escuchar cada cosa, que no es lo mismo cuando alguien pone
/// algo largo.
pub fn momento_de_inicio(ahora: i64, posicion_segundos: u64) -> i64 {
    // `.max(0)` y no sólo `saturating_sub`, que satura en `i64::MIN` y no en
    // cero: con el reloj del sistema mal puesto saldría un momento negativo, y
    // Last.fm rechaza el scrobble entero.
    ahora.saturating_sub(posicion_segundos as i64).max(0)
}

/// Cuándo empezó la cursada que está sonando.
///
/// Se calcula al estrenar el tema y se guarda hasta que el tema cambie.
static COMENZO_EN: Mutex<Option<i64>> = Mutex::new(None);

/// El momento que va en el scrobble: el guardado, o uno nuevo si esto estrena.
///
/// **No se recalcula al final.** `position_seconds` es la posición de
/// reproducción y no avanza durante la pausa: un tema que estuvo veinte minutos
/// en pausa llega al umbral con `ahora - posicion` veinte minutos más tarde de
/// cuando arrancó de verdad, y el historial de allá queda ordenado por algo que
/// no pasó.
pub fn momento_de_la_cursada(
    guardado: Option<i64>,
    estrena: bool,
    ahora: i64,
    posicion_segundos: u64,
) -> i64 {
    match guardado {
        Some(momento) if !estrena => momento,
        _ => momento_de_inicio(ahora, posicion_segundos),
    }
}

enum Mensaje {
    // `es_remota` viaja con la escucha para poder re-chequear el ajuste al
    // mandar: algo encolado cuando las remotas estaban habilitadas no debe salir
    // si entre medio se apagó. El `Escucha` no lo lleva porque es metadata de la
    // pista, no de su origen.
    Suena {
        escucha: Box<Escucha>,
        es_remota: bool,
    },
    Scrobble {
        escucha: Box<Escucha>,
        es_remota: bool,
    },
    Sesion(Option<Sesion>),
}

/// El canal hacia el hilo que habla con Last.fm, más las claves.
struct Enlace {
    envio: Mutex<Sender<Mensaje>>,
    claves: Claves,
}

static ENLACE: OnceLock<Option<Enlace>> = OnceLock::new();

/// El enlace, armándolo la primera vez. `None` es «no hay claves», que es el
/// caso de casi todo el mundo y no es un error.
fn enlace() -> Option<&'static Enlace> {
    ENLACE.get_or_init(arrancar).as_ref()
}

fn arrancar() -> Option<Enlace> {
    let claves = claves()?;
    let (envio, recepcion) = mpsc::channel::<Mensaje>();
    let del_hilo = claves.clone();

    std::thread::Builder::new()
        .name("lastfm".into())
        .spawn(move || atender(del_hilo, &recepcion))
        .map_err(|error| eprintln!("[lastfm] No se pudo crear el hilo: {error}"))
        .ok()?;

    Some(Enlace {
        envio: Mutex::new(envio),
        claves,
    })
}

/// El hilo. Espera mensajes y los manda; nada de esto vuelve a quien llamó.
fn atender(claves: Claves, recepcion: &Receiver<Mensaje>) {
    let cliente = match Cliente::nuevo(claves) {
        Ok(cliente) => cliente,
        Err(error) => {
            eprintln!("[lastfm] {error}");
            return;
        }
    };

    let mut sesion = sesion_guardada();

    while let Ok(mensaje) = recepcion.recv() {
        match mensaje {
            // Vincular y desvincular llegan por acá: la sesión se establece con
            // la aplicación abierta, así que leerla sólo al arrancar dejaría el
            // scrobbling apagado hasta el próximo inicio.
            Mensaje::Sesion(nueva) => sesion = nueva,
            // El corte por fuente se aplica acá, al mandar, no al encolar: así una
            // escucha remota encolada no sale si entre medio se apagó el ajuste.
            // Para una local el ajuste ni se consulta.
            Mensaje::Suena { escucha, es_remota } => {
                if fuente_publicable(es_remota, scrobble_remoto_habilitado) {
                    if let Some(sesion) = &sesion {
                        if let Err(error) = cliente.ahora_suena(&escucha, sesion) {
                            eprintln!("[lastfm] no se pudo avisar qué está sonando: {error}");
                        }
                    }
                }
            }
            Mensaje::Scrobble { escucha, es_remota } => {
                if fuente_publicable(es_remota, scrobble_remoto_habilitado) {
                    if let Some(sesion) = &sesion {
                        if let Err(error) = cliente.scrobble(&escucha, sesion) {
                            eprintln!("[lastfm] no se pudo mandar la escucha: {error}");
                        }
                    }
                }
            }
        }
    }
}

fn enviar(mensaje: Mensaje) {
    let Some(enlace) = enlace() else {
        return;
    };

    let Ok(envio) = enlace.envio.lock() else {
        return;
    };

    // Que el hilo se haya ido no se le cuenta a nadie: esto es contabilidad.
    let _ = envio.send(mensaje);
}

/// Lo que hay que contarle a Last.fm de este tic de reproducción.
///
/// Casi siempre nada: el hilo de audio llama a esto dos veces por segundo y las
/// dos novedades pasan una vez por tema.
pub fn contar(
    novedades: &crate::historial::Novedades,
    snapshot: &crate::structs::PlaybackProgressEvent,
) {
    if !novedades.empezo && !novedades.anotada {
        return;
    }

    if enlace().is_none() {
        return;
    }

    let Some(sonando) = snapshot.now_playing.as_ref() else {
        return;
    };

    // De qué fuente viene lo que suena. El `path` del «suena ahora» es el
    // `public_id` remoto (`subsonic:…`) o la ruta del archivo local. Cortamos por
    // fuente en las DOS puntas: acá al encolar —con el ajuste apagado no encolamos
    // escuchas remotas, así prenderlo después no libera reproducción anterior al
    // consentimiento— y en `atender` al mandar —así apagarlo frena lo ya encolado—.
    // El momento de arranque (`COMENZO_EN`) se guarda antes del corte, para que se
    // siga llevando aunque la escucha remota no salga.
    let es_remota = es_fuente_remota(&sonando.path);

    let ahora = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|desde| desde.as_secs() as i64)
        .unwrap_or_default();

    let momento = {
        let Ok(mut guardado) = COMENZO_EN.lock() else {
            return;
        };

        let momento = momento_de_la_cursada(
            *guardado,
            novedades.empezo,
            ahora,
            snapshot.position_seconds,
        );
        *guardado = Some(momento);
        momento
    };

    // Corte por fuente al encolar (ver la nota de arriba). El `COMENZO_EN` ya quedó
    // guardado; sólo frenamos que esto entre a la cola. `atender` vuelve a chequear
    // al mandar. Se evalúa sólo en eventos (empezó / anotada), no en cada cursada.
    if !fuente_publicable(es_remota, scrobble_remoto_habilitado) {
        return;
    }

    let Some(escucha) = escucha_publicable(
        &sonando.artist,
        &sonando.title,
        &sonando.album,
        sonando.duration_seconds,
        momento,
    ) else {
        return;
    };

    if novedades.empezo {
        enviar(Mensaje::Suena {
            escucha: Box::new(escucha.clone()),
            es_remota,
        });
    }

    if novedades.anotada {
        enviar(Mensaje::Scrobble {
            escucha: Box::new(escucha),
            es_remota,
        });
    }
}

/// Si hay clave de API y con quién está vinculado.
pub fn estado() -> Estado {
    Estado {
        configurado: enlace().is_some(),
        usuario: sesion_guardada().map(|sesion| sesion.usuario),
        scrobble_remoto: scrobble_remoto_habilitado(),
    }
}

/// Pide un token y devuelve la dirección que hay que abrir para autorizarlo.
///
/// El token todavía no sirve para nada: recién después de que alguien apruebe
/// en esa página se lo puede cambiar por una sesión, con [`confirmar`].
pub fn pedir_autorizacion() -> Result<(String, String), String> {
    let cliente = cliente_suelto()?;
    let token = cliente.pedir_token()?;
    let direccion = format!(
        "{PAGINA_DE_AUTORIZACION}?api_key={}&token={token}",
        cliente.claves.api_key
    );

    Ok((token, direccion))
}

/// Cambia el token ya aprobado por la sesión, y la guarda.
pub fn confirmar(token: &str) -> Result<Estado, String> {
    let sesion = cliente_suelto()?.pedir_sesion(token)?;
    guardar_sesion(Some(&sesion))?;
    enviar(Mensaje::Sesion(Some(sesion)));

    Ok(estado())
}

/// Desvincula la cuenta. No le avisa a Last.fm: la sesión no vence y lo único
/// que hay que hacer es dejar de usarla.
pub fn desvincular() -> Result<Estado, String> {
    // Al hilo **primero**, y pase lo que pase con la base. Si se avisara
    // después del `?`, un disco lleno dejaría el scrobbling andando: alguien
    // pidió desvincular, la escritura falló, y sus escuchas seguirían saliendo
    // hasta cerrar la aplicación. Dejar de mandar es siempre la dirección
    // segura; empezar a mandar no lo es, que es por qué `confirmar` hace lo
    // contrario y sólo avisa si la sesión quedó guardada.
    enviar(Mensaje::Sesion(None));
    guardar_sesion(None)?;

    Ok(estado())
}

/// Un cliente para las dos llamadas de autorización, que pasan una vez en la
/// vida y no van por el hilo.
fn cliente_suelto() -> Result<Cliente, String> {
    let enlace = enlace().ok_or_else(|| {
        "Sin clave de API de Last.fm. Se configura con VASAK_LASTFM_API_KEY y \
         VASAK_LASTFM_API_SECRET, o con `resonance.lastfm_api_key` y \
         `resonance.lastfm_api_secret` en ~/.config/vasak/vasak.conf"
            .to_string()
    })?;

    Cliente::nuevo(enlace.claves.clone())
}

#[cfg(test)]
mod pruebas {
    use super::*;

    fn sesion() -> Sesion {
        Sesion {
            clave: "sk123".to_string(),
            usuario: "alguien".to_string(),
        }
    }

    fn escucha() -> Escucha {
        Escucha {
            artista: "Patricio Rey".to_string(),
            titulo: "La bestia pop".to_string(),
            album: Some("¡Gulp!".to_string()),
            duracion_segundos: 231,
            momento: 1_700_000_000,
        }
    }

    /// #119: el consentimiento sigue a la conexión; desvincular lo apaga.
    #[test]
    fn desvincular_apaga_el_scrobbling_remoto_y_vacia_la_sesion() {
        let ajustes = ajustes_de_sesion(None);
        assert!(ajustes.contains(&(CLAVE_SCROBBLE_REMOTO, "0".to_string())));
        assert!(ajustes.contains(&(CLAVE_DE_SESION, String::new())));
        assert!(ajustes.contains(&(CLAVE_DE_USUARIO, String::new())));
    }

    /// Vincular conserva el consentimiento: no lo escribe, ni encendido ni apagado.
    #[test]
    fn vincular_guarda_la_sesion_y_no_toca_el_scrobbling_remoto() {
        let sesion = sesion();
        let ajustes = ajustes_de_sesion(Some(&sesion));
        assert!(ajustes.contains(&(CLAVE_DE_SESION, "sk123".to_string())));
        assert!(ajustes.contains(&(CLAVE_DE_USUARIO, "alguien".to_string())));
        assert!(ajustes
            .iter()
            .all(|(clave, _)| *clave != CLAVE_SCROBBLE_REMOTO));
    }

    /// Escenario 1: una remota (Subsonic) no se publica con el ajuste por
    /// omisión, que es apagado.
    #[test]
    fn una_pista_remota_no_se_publica_con_el_ajuste_apagado() {
        assert!(es_fuente_remota("subsonic:1:42"));
        assert!(!fuente_publicable(true, || false));
    }

    /// Escenario 3: el ajuste encendido habilita las remotas.
    #[test]
    fn una_pista_remota_se_publica_si_se_habilito() {
        assert!(fuente_publicable(true, || true));
    }

    /// Escenario 2: las locales siempre, y sin consultar el ajuste: el camino
    /// común no toca la base.
    #[test]
    fn una_pista_local_se_publica_sin_consultar_el_ajuste() {
        let consultas = std::cell::Cell::new(0);
        let consulta = || {
            consultas.set(consultas.get() + 1);
            false
        };
        assert!(fuente_publicable(false, consulta));
        assert_eq!(consultas.get(), 0);
        assert!(fuente_publicable(false, || {
            panic!("una local no debe consultar el ajuste")
        }));
    }

    /// El ajuste se lee al mandar, no al encolar: la misma escucha remota
    /// (clasificada una sola vez) sale o no según lo que valga el ajuste en el
    /// momento de preguntar.
    #[test]
    fn la_remota_ya_clasificada_sigue_el_ajuste_del_momento_de_mandar() {
        let es_remota = es_fuente_remota("subsonic:1:42");
        let ajuste = std::cell::Cell::new(true);

        assert!(fuente_publicable(es_remota, || ajuste.get()));
        ajuste.set(false);
        assert!(!fuente_publicable(es_remota, || ajuste.get()));
    }

    #[test]
    fn solo_las_rutas_subsonic_son_fuente_remota() {
        assert!(es_fuente_remota("subsonic:1:42"));
        assert!(es_fuente_remota("subsonic:casa:abc"));
        assert!(!es_fuente_remota("/home/pato/Musica/tema.mp3"));
        assert!(!es_fuente_remota("radio:rock"));
        assert!(!es_fuente_remota(""));
        assert!(!es_fuente_remota("/musica/subsonic:1:42"));
    }

    #[test]
    fn el_ajuste_remoto_solo_se_enciende_con_uno() {
        assert!(scrobble_remoto_de(Some("1")));
        assert!(scrobble_remoto_de(Some(" 1 ")));
        assert!(!scrobble_remoto_de(None));
        assert!(!scrobble_remoto_de(Some("")));
        assert!(!scrobble_remoto_de(Some("0")));
        assert!(!scrobble_remoto_de(Some("true")));
        assert!(!scrobble_remoto_de(Some("x")));
    }

    /// El byte 0 tiene que salir «00» y no «0»: una firma a la que le falta un
    /// carácter la rechaza Last.fm entera, y pasa una vez de cada dieciséis.
    #[test]
    fn el_hexadecimal_rellena_con_cero() {
        assert_eq!(a_hexadecimal(&[0, 1, 255, 16]), "0001ff10");
    }

    /// La firma es el md5 de clave y valor pegados, **en orden de clave**, con
    /// el secreto al final. El valor esperado está calculado afuera: si lo
    /// calculara acá con el mismo código, la prueba diría que sí a cualquier
    /// cosa.
    #[test]
    fn la_firma_es_el_md5_de_los_parametros_ordenados() {
        let mut parametros = BTreeMap::new();
        // A propósito al revés: lo que ordena es el mapa, no quien llama.
        parametros.insert("b", "2".to_string());
        parametros.insert("a", "1".to_string());

        assert_eq!(firmar(&parametros, "s"), "1d0396bcbc2c54e569e7af9cf9c4685e");
    }

    #[test]
    fn la_firma_incluye_el_metodo_y_la_clave() {
        let mut parametros = BTreeMap::new();
        parametros.insert("method", "auth.getToken".to_string());
        parametros.insert("api_key", "ABC".to_string());

        assert_eq!(
            firmar(&parametros, "secreto"),
            "496837e25623ea164514748940a79235"
        );
    }

    /// Un perfil lleno de «Unknown Artist» es peor que un hueco, y un scrobble
    /// no se borra solo.
    #[test]
    fn no_se_manda_lo_que_no_tiene_artista() {
        assert_eq!(
            escucha_publicable("Unknown Artist", "Un tema", "Un disco", 200, 1),
            None
        );
        assert_eq!(
            escucha_publicable("   ", "Un tema", "Un disco", 200, 1),
            None
        );
    }

    #[test]
    fn no_se_manda_lo_que_no_tiene_titulo() {
        assert_eq!(
            escucha_publicable("Alguien", "Unknown Title", "Un disco", 200, 1),
            None
        );
        assert_eq!(escucha_publicable("Alguien", "", "Un disco", 200, 1), None);
    }

    /// El disco desconocido **no** descarta la escucha: se manda sin álbum, que
    /// es un hueco que Last.fm sabe llenar solo.
    #[test]
    fn el_disco_desconocido_se_manda_vacio_y_no_descarta() {
        let publicable = escucha_publicable("Alguien", "Un tema", "Unknown Album", 200, 1)
            .expect("la escucha se manda igual");

        assert_eq!(publicable.album, None);
        assert_eq!(publicable.artista, "Alguien");
    }

    #[test]
    fn los_espacios_de_los_costados_no_viajan() {
        let publicable = escucha_publicable("  Alguien  ", " Un tema ", " Un disco ", 200, 1)
            .expect("la escucha se manda");

        assert_eq!(publicable.artista, "Alguien");
        assert_eq!(publicable.titulo, "Un tema");
        assert_eq!(publicable.album.as_deref(), Some("Un disco"));
    }

    /// Media configuración es lo mismo que ninguna: sin secreto no se puede
    /// firmar ni la primera llamada.
    #[test]
    fn hacen_falta_las_dos_claves() {
        assert_eq!(claves_de(Some("abc"), None), None);
        assert_eq!(claves_de(None, Some("xyz")), None);
        assert_eq!(claves_de(Some("abc"), Some("  ")), None);
        assert_eq!(
            claves_de(Some(" abc "), Some(" xyz ")),
            Some(Claves {
                api_key: "abc".to_string(),
                secreto: "xyz".to_string(),
            })
        );
    }

    /// Last.fm quiere cuándo **arrancó** el tema. Mandar el momento en que se
    /// cruzó el umbral deja el historial ordenado por otra cosa.
    #[test]
    fn el_momento_es_el_del_principio_del_tema() {
        assert_eq!(momento_de_inicio(1_000, 120), 880);
        assert_eq!(momento_de_inicio(1_000, 0), 1_000);
    }

    /// Una pausa larga no corre el momento de arranque.
    ///
    /// Es lo que pasa en la vida real: alguien pone un tema, lo pausa, vuelve
    /// media hora después y lo termina. La posición no avanzó durante la pausa,
    /// así que recalcular al final pondría la escucha media hora más tarde de
    /// cuando arrancó.
    #[test]
    fn una_pausa_larga_no_corre_el_momento() {
        // Estrena a las 1000, desde el principio.
        let al_estrenar = momento_de_la_cursada(None, true, 1_000, 0);
        assert_eq!(al_estrenar, 1_000);

        // Media hora de pausa y recién ahí cruza el umbral, en el segundo 90.
        let al_anotar = momento_de_la_cursada(Some(al_estrenar), false, 2_890, 90);

        assert_eq!(al_anotar, 1_000, "sigue siendo cuando arrancó");
        assert_ne!(
            al_anotar, 2_800,
            "y no cuando habría dicho la cuenta de antes"
        );
    }

    /// Y estrenar otro tema sí recalcula: lo guardado es de la cursada anterior.
    #[test]
    fn estrenar_otro_tema_calcula_uno_nuevo() {
        assert_eq!(momento_de_la_cursada(Some(1_000), true, 5_000, 0), 5_000);
    }

    /// Sin nada guardado no queda más que calcularlo, que es lo que pasaba
    /// siempre antes.
    #[test]
    fn sin_nada_guardado_se_calcula() {
        assert_eq!(momento_de_la_cursada(None, false, 1_000, 120), 880);
    }

    /// Un reloj que todavía no arrancó no puede dar un momento negativo, que
    /// Last.fm rechaza.
    #[test]
    fn el_momento_no_se_va_abajo_de_cero() {
        assert_eq!(momento_de_inicio(10, 120), 0);
    }

    /// `timestamp` es de la escucha terminada. En «esto está sonando» no
    /// existe, y mandarlo igual haría que la firma no cierre del lado de allá.
    #[test]
    fn el_momento_solo_va_en_el_scrobble() {
        let del_scrobble = parametros_de(&escucha(), &sesion(), true);
        let del_ahora_suena = parametros_de(&escucha(), &sesion(), false);

        assert_eq!(
            del_scrobble.get("timestamp").map(String::as_str),
            Some("1700000000")
        );
        assert_eq!(del_ahora_suena.get("timestamp"), None);
    }

    #[test]
    fn los_parametros_llevan_lo_que_hay_que_llevar() {
        let parametros = parametros_de(&escucha(), &sesion(), true);

        assert_eq!(
            parametros.get("artist").map(String::as_str),
            Some("Patricio Rey")
        );
        assert_eq!(
            parametros.get("track").map(String::as_str),
            Some("La bestia pop")
        );
        assert_eq!(parametros.get("album").map(String::as_str), Some("¡Gulp!"));
        assert_eq!(parametros.get("duration").map(String::as_str), Some("231"));
        assert_eq!(parametros.get("sk").map(String::as_str), Some("sk123"));
    }

    /// Contra Last.fm de verdad, que es lo único que puede decir si el pedido
    /// sale bien armado: la ruta, los parámetros, el `format=json` y —sobre
    /// todo— que un error de la API venga con **código HTTP 200** y el problema
    /// adentro del cuerpo. Mirar el estado HTTP no alcanza, y eso no se puede
    /// comprobar sin salir a la red.
    ///
    /// Con una clave inventada la respuesta es el error 10. La mitad
    /// autenticada —mandar una escucha— necesita una clave real, así que no se
    /// puede probar acá.
    ///
    /// Marcada `ignore`: sale a internet, y una prueba que falla porque no hay
    /// red no dice nada de este código. Se corre a mano con
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore = "sale a la red"]
    fn lastfm_contesta_lo_que_este_codigo_espera() {
        let cliente = Cliente::nuevo(Claves {
            api_key: "clave-inventada".to_string(),
            secreto: "secreto-inventado".to_string(),
        })
        .expect("el cliente se arma");

        let fallo = cliente
            .pedir_token()
            .expect_err("una clave inventada no puede funcionar");

        assert!(
            fallo.contains("(10)"),
            "tendría que ser el error 10 de Last.fm, y fue: {fallo}"
        );
        assert!(
            fallo.contains("Invalid API key"),
            "y tendría que traer el mensaje de allá, y fue: {fallo}"
        );
    }

    /// Un campo vacío en la firma es una firma distinta: si no hay álbum, la
    /// clave no va, no va vacía.
    #[test]
    fn lo_que_no_se_sabe_no_ocupa_lugar() {
        let sin_nada = Escucha {
            album: None,
            duracion_segundos: 0,
            ..escucha()
        };
        let parametros = parametros_de(&sin_nada, &sesion(), true);

        assert_eq!(parametros.get("album"), None);
        assert_eq!(parametros.get("duration"), None);
    }
}
