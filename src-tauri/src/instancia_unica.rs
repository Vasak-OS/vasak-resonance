//! Instancia única: una sola copia de Resonance por sesión.
//!
//! Abrir un audio con el reproductor ya corriendo —lo que hace el «abrir con»
//! del gestor de archivos, o `vasak-resonance cancion.flac` desde la terminal—
//! levantaba un segundo proceso: otro WebKit de ~150 MB, otra ventana, y dos
//! reproductores peleándose por la salida de audio. Con
//! `tauri-plugin-single-instance` la segunda invocación no arranca nada: le pasa
//! sus argumentos a la copia viva y sale. Acá vive todo el pegamento de esa
//! entrega —traer la ventana al frente y encolar el audio en la instancia que
//! ya suena—, separado de `lib.rs` a propósito.

use std::path::Path;
use std::sync::mpsc::{channel, Sender};
use std::sync::OnceLock;

use tauri::{AppHandle, Manager};

use crate::audio_manager::AudioState;

/// Con qué nombre se le pide al escritorio traer la ventana al frente.
#[cfg(target_os = "linux")]
const APP_ID: &str = "vasak-resonance";

/// Normaliza un argumento que puede venir como URI `file://`.
///
/// El gestor de archivos pasa `file:///home/.../cancion.flac`; la terminal pasa
/// una ruta pelada. Se cubren las dos, más la variante `file://localhost/…` que
/// algunos entornos todavía emiten. Al venir como URI **se decodifican los
/// porcentajes** (`song%20name.flac` → `song name.flac`), que es como el gestor
/// de archivos escapa los espacios; sin eso el archivo no se encontraba. Una
/// ruta pelada no se decodifica: un `%20` literal escrito en la terminal es
/// parte del nombre.
pub(crate) fn ruta_desde_argumento(raw: &str) -> String {
    let resto = raw
        .strip_prefix("file://localhost")
        .or_else(|| raw.strip_prefix("file://"));
    match resto {
        Some(resto) => urlencoding::decode(resto)
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| resto.to_string()),
        None => raw.to_string(),
    }
}

/// El primer argumento que es un archivo existente, listo para reproducir.
///
/// Devuelve la ruta ya resuelta y absoluta. Las rutas relativas se resuelven
/// contra `base` —el directorio desde el que se invocó—, no contra el del
/// proceso vivo: `vasak-resonance cancion.flac` desde otra carpeta tiene que
/// encontrar *esa* canción. Se queda con el primero y nada más: abrir el
/// reproductor con varios archivos reproduce uno, no abre una ventana por cada
/// uno. Un argumento que no es un archivo (una bandera, una ruta que no existe)
/// se saltea sin ruido.
pub(crate) fn primer_audio<I>(args: I, base: &Path) -> Option<String>
where
    I: IntoIterator<Item = String>,
{
    for raw in args {
        let candidato = ruta_desde_argumento(&raw);
        let relativa = Path::new(&candidato);
        let ruta = if relativa.is_absolute() {
            relativa.to_path_buf()
        } else {
            base.join(relativa)
        };
        if ruta.is_file() {
            return Some(ruta.to_string_lossy().into_owned());
        }
    }
    None
}

/// Una petición para el único hilo que reproduce.
enum Peticion {
    /// El reproductor vivo, que `setup` registra una vez.
    Estado(Box<AudioState>),
    /// Una ruta ya resuelta para reproducir.
    Reproducir(String),
}

/// Emisor hacia el hilo de reproducción, creado la primera vez que se usa.
static COLA: OnceLock<Sender<Peticion>> = OnceLock::new();

/// El emisor de la cola de reproducción, arrancando su hilo la primera vez.
///
/// Un **solo** hilo atiende todo en el orden en que se mandó: dos invocaciones
/// casi simultáneas no se cruzan y la canción que gana es la última pedida, no
/// la que un hilo suelto haya alcanzado a mandar primero. Y si una ruta llega
/// antes de que `setup` registre el `AudioState` —una segunda invocación durante
/// el arranque—, **no se pierde**: queda guardada y se reproduce apenas el
/// estado está.
fn cola() -> &'static Sender<Peticion> {
    COLA.get_or_init(|| {
        let (tx, rx) = channel::<Peticion>();
        std::thread::spawn(move || {
            let mut estado: Option<AudioState> = None;
            let mut pendientes: Vec<String> = Vec::new();
            for peticion in rx {
                match peticion {
                    Peticion::Estado(nuevo) => {
                        let nuevo = *nuevo;
                        for ruta in pendientes.drain(..) {
                            reproducir(&nuevo, ruta);
                        }
                        estado = Some(nuevo);
                    }
                    Peticion::Reproducir(ruta) => match &estado {
                        Some(estado) => reproducir(estado, ruta),
                        None => pendientes.push(ruta),
                    },
                }
            }
        });
        tx
    })
}

/// Reproduce una ruta, dejando el error en el diario en vez de tragárselo: un
/// archivo que existe pero no se puede decodificar levanta la ventana y no suena
/// nada, y sin esto no quedaba ni rastro de por qué.
fn reproducir(estado: &AudioState, ruta: String) {
    if let Err(e) = estado.play_file(ruta, None) {
        eprintln!("[vasak-resonance] no se pudo reproducir el archivo pedido: {e}");
    }
}

/// Registra el reproductor vivo en la cola. Se llama una vez desde `setup`.
pub fn registrar_estado(estado: AudioState) {
    let _ = cola().send(Peticion::Estado(Box::new(estado)));
}

/// Encola una ruta ya resuelta para reproducir en la instancia viva.
pub fn encolar_reproduccion(ruta: String) {
    let _ = cola().send(Peticion::Reproducir(ruta));
}

/// El pedido `PresentApp` al escritorio, sin mandarlo: separado para poder
/// probar que va sin esperar respuesta y sin arrancar el escritorio.
#[cfg(target_os = "linux")]
fn present_app_message() -> zbus::Result<zbus::message::Message> {
    zbus::message::Message::method_call("/org/vasak/os/Desktop", "PresentApp")
        .and_then(|b| b.destination("org.vasak.os.Desktop"))
        .and_then(|b| b.interface("org.vasak.os.Desktop"))
        .and_then(|b| b.with_flags(zbus::message::Flags::NoReplyExpected))
        // Y sin arrancar el escritorio si no está: traer el reproductor al frente
        // no tiene por qué encenderlo. `NoReplyExpected` no evita esa activación,
        // hace falta pedirlo aparte.
        .and_then(|b| b.with_flags(zbus::message::Flags::NoAutoStart))
        .and_then(|b| b.build(&(APP_ID,)))
}

/// Le pide al escritorio que ponga esta ventana adelante.
///
/// En Wayland un cliente **no puede** traerse solo al frente: el protocolo no lo
/// permite y `set_focus` no hace nada. Sin esto, abrir una canción con el
/// reproductor ya abierto la reproducía en una ventana que seguía detrás de la
/// terminal desde donde se lo llamó, y parecía que no había pasado nada. Es el
/// mismo mensaje que usan `vasak-text` y `vasak-settings`.
#[cfg(target_os = "linux")]
async fn pedir_al_frente() {
    let conexion = match zbus::Connection::session().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[vasak-resonance] sin bus de sesión para pedir el frente: {e}");
            return;
        }
    };

    match present_app_message() {
        Ok(mensaje) => {
            if let Err(e) = conexion.send(&mensaje).await {
                eprintln!("[vasak-resonance] no se pudo pedir traer la ventana al frente: {e}");
            }
        }
        Err(e) => {
            eprintln!("[vasak-resonance] no se pudo armar el pedido de traer al frente: {e}")
        }
    }
}

/// Lo que corre dentro del proceso vivo cuando llega una segunda invocación:
/// trae la ventana principal al frente y, si venía un audio por argumento, lo
/// reproduce en la instancia que ya está sonando en vez de abrir otra.
///
/// `cwd` es el directorio desde el que se hizo la segunda invocación, no el del
/// proceso vivo: las rutas relativas se resuelven contra ése.
pub fn traer_al_frente_y_reproducir(app: &AppHandle, argv: Vec<String>, cwd: &Path) {
    // Primero al frente: aunque no venga ningún archivo, alguien pidió abrir el
    // reproductor y tiene que verlo.
    if let Some(ventana) = app.get_webview_window("main") {
        let _ = ventana.unminimize();
        let _ = ventana.show();
        let _ = ventana.set_focus();
        #[cfg(target_os = "linux")]
        tauri::async_runtime::spawn(pedir_al_frente());
    }

    // El `argv` de la segunda invocación trae el ejecutable en la posición 0.
    if let Some(ruta) = primer_audio(argv.into_iter().skip(1), cwd) {
        encolar_reproduccion(ruta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn una_ruta_pelada_queda_igual() {
        assert_eq!(ruta_desde_argumento("/home/u/a.flac"), "/home/u/a.flac");
    }

    #[test]
    fn una_uri_file_pierde_el_prefijo() {
        assert_eq!(
            ruta_desde_argumento("file:///home/u/a.flac"),
            "/home/u/a.flac"
        );
    }

    #[test]
    fn una_uri_file_localhost_pierde_el_prefijo() {
        assert_eq!(
            ruta_desde_argumento("file://localhost/home/u/a.flac"),
            "/home/u/a.flac"
        );
    }

    #[test]
    fn una_uri_file_decodifica_los_porcentajes() {
        assert_eq!(
            ruta_desde_argumento("file:///a/song%20name.flac"),
            "/a/song name.flac"
        );
    }

    #[test]
    fn una_ruta_pelada_con_porcentaje_literal_no_se_decodifica() {
        assert_eq!(
            ruta_desde_argumento("/home/u/a%20b.flac"),
            "/home/u/a%20b.flac"
        );
    }

    #[test]
    fn una_bandera_no_se_toca() {
        assert_eq!(ruta_desde_argumento("--minimized"), "--minimized");
    }

    #[test]
    fn primer_audio_resuelve_una_ruta_relativa_contra_la_base() {
        let base = tempfile::tempdir().unwrap();
        File::create(base.path().join("cancion.flac")).unwrap();
        let esperado = base.path().join("cancion.flac");
        assert_eq!(
            primer_audio(vec!["cancion.flac".to_string()], base.path()),
            Some(esperado.to_string_lossy().into_owned())
        );
    }

    #[test]
    fn primer_audio_deja_intacta_una_ruta_absoluta() {
        let dir = tempfile::tempdir().unwrap();
        let otra_base = tempfile::tempdir().unwrap();
        let real = dir.path().join("a.flac");
        File::create(&real).unwrap();
        let real = real.to_string_lossy().to_string();
        assert_eq!(
            primer_audio(vec![real.clone()], otra_base.path()),
            Some(real)
        );
    }

    #[test]
    fn primer_audio_encuentra_una_uri_con_espacios_codificados() {
        let dir = tempfile::tempdir().unwrap();
        let otra_base = tempfile::tempdir().unwrap();
        let real = dir.path().join("a b.flac");
        File::create(&real).unwrap();
        let uri = format!("file://{}/a%20b.flac", dir.path().display());
        assert_eq!(
            primer_audio(vec![uri], otra_base.path()),
            Some(real.to_string_lossy().into_owned())
        );
    }

    #[test]
    fn primer_audio_saltea_banderas_e_inexistentes() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("a.flac");
        File::create(&real).unwrap();
        let real = real.to_string_lossy().to_string();
        let args = vec![
            "--flag".to_string(),
            "/no/existe/x.flac".to_string(),
            format!("file://{real}"),
        ];
        assert_eq!(primer_audio(args, dir.path()), Some(real));
    }

    #[test]
    fn primer_audio_respeta_el_orden_y_toma_solo_el_primero() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.flac");
        let b = dir.path().join("b.flac");
        File::create(&a).unwrap();
        File::create(&b).unwrap();
        let a = a.to_string_lossy().to_string();
        let b = b.to_string_lossy().to_string();
        assert_eq!(
            primer_audio(vec![a.clone(), b.clone()], dir.path()),
            Some(a)
        );
        assert_eq!(primer_audio(vec![b.clone()], dir.path()), Some(b));
    }

    #[test]
    fn primer_audio_ignora_un_directorio() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        assert_eq!(primer_audio(vec![d], dir.path()), None);
    }

    #[test]
    fn primer_audio_sin_archivos_devuelve_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(primer_audio(Vec::<String>::new(), dir.path()), None);
        assert_eq!(
            primer_audio(
                vec!["--x".to_string(), "/no/existe".to_string()],
                dir.path()
            ),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn el_pedido_al_frente_va_al_escritorio_sin_respuesta_ni_arranque() {
        use zbus::message::Flags;
        let mensaje = present_app_message().expect("el pedido se arma");
        let cabecera = mensaje.header();
        assert_eq!(
            cabecera.destination().map(|d| d.as_str()),
            Some("org.vasak.os.Desktop")
        );
        assert_eq!(
            cabecera.interface().map(|i| i.as_str()),
            Some("org.vasak.os.Desktop")
        );
        assert_eq!(cabecera.member().map(|m| m.as_str()), Some("PresentApp"));
        assert_eq!(
            cabecera.path().map(|p| p.as_str()),
            Some("/org/vasak/os/Desktop")
        );
        let banderas = cabecera.primary().flags();
        assert!(banderas.contains(Flags::NoReplyExpected));
        assert!(banderas.contains(Flags::NoAutoStart));
        let (id,): (String,) = mensaje.body().deserialize().expect("cuerpo (s)");
        assert_eq!(id, APP_ID);
    }
}
