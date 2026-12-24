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

use tauri::{AppHandle, Manager};

use crate::audio_manager::AudioState;

/// Con qué nombre se le pide al escritorio traer la ventana al frente.
#[cfg(target_os = "linux")]
const APP_ID: &str = "vasak-resonance";

/// Normaliza un argumento que puede venir como URI `file://`.
///
/// El gestor de archivos pasa `file:///home/.../cancion.flac`; la terminal pasa
/// una ruta pelada. Se cubren las dos, más la variante `file://localhost/…` que
/// algunos entornos todavía emiten. No decodifica porcentajes a propósito: es el
/// mismo criterio con el que el arranque en frío venía resolviendo la ruta, y
/// cambiarlo es harina de otro costal.
pub(crate) fn ruta_desde_argumento(raw: &str) -> String {
    if let Some(resto) = raw.strip_prefix("file://localhost") {
        resto.to_string()
    } else if let Some(resto) = raw.strip_prefix("file://") {
        resto.to_string()
    } else {
        raw.to_string()
    }
}

/// El primer argumento que es un archivo existente, listo para reproducir.
///
/// Devuelve la ruta ya normalizada. Se queda con el primero y nada más: abrir el
/// reproductor con varios archivos reproduce uno, no abre una ventana por cada
/// uno. Un argumento que no es un archivo (una bandera, una ruta que no existe)
/// se saltea sin ruido.
pub(crate) fn primer_audio<I>(args: I) -> Option<String>
where
    I: IntoIterator<Item = String>,
{
    for raw in args {
        let candidato = ruta_desde_argumento(&raw);
        let ruta = std::path::Path::new(&candidato);
        if ruta.exists() && ruta.is_file() {
            return Some(candidato);
        }
    }
    None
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
pub fn traer_al_frente_y_reproducir(app: &AppHandle, argv: Vec<String>) {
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
    if let Some(ruta) = primer_audio(argv.into_iter().skip(1)) {
        if let Some(estado) = app.try_state::<AudioState>() {
            let estado = estado.inner().clone();
            // En un hilo aparte: `play_file` encola en el hilo de audio y no
            // tiene por qué bloquear el callback del plugin.
            std::thread::spawn(move || {
                let _ = estado.play_file(ruta, None);
            });
        }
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
    fn una_bandera_no_se_toca() {
        assert_eq!(ruta_desde_argumento("--minimized"), "--minimized");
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
        assert_eq!(primer_audio(args), Some(real));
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
        assert_eq!(primer_audio(vec![a.clone(), b.clone()]), Some(a));
        assert_eq!(primer_audio(vec![b.clone()]), Some(b));
    }

    #[test]
    fn primer_audio_ignora_un_directorio() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().to_string();
        assert_eq!(primer_audio(vec![d]), None);
    }

    #[test]
    fn primer_audio_sin_archivos_devuelve_none() {
        assert_eq!(primer_audio(Vec::<String>::new()), None);
        assert_eq!(
            primer_audio(vec!["--x".to_string(), "/no/existe".to_string()]),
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
