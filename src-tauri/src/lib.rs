mod audio;
mod audio_manager;
#[cfg(target_os = "linux")]
mod bandeja;
mod commands;
mod db;
mod discord;
mod historial;
mod instancia_unica;
mod lastfm;
#[cfg(target_os = "linux")]
mod layer_shell;
mod lyrics;
mod mando;
mod metadata_fetcher;
mod modos;
#[cfg(target_os = "linux")]
mod mpris;
mod radio;
mod remote_control;
mod structs;
mod subsonic;
mod subsonic_store;
#[cfg(target_os = "linux")]
mod wayfire_ipc;

use audio_manager::AudioState;
use commands::audio_control::{
    get_playback_snapshot, pause, play_file, resume, seek, set_crossfade, set_next_track,
    set_volume, stop,
};
use commands::indexing::{scan_default_music_folder, scan_music_folders};
use commands::library::{list_library_tracks, save_library_track, search_library_tracks};
use commands::lyrics::fetch_lyrics;
use commands::metadata::fetch_album_cover_command;
use commands::playback::handle_dropped_file;
use commands::playlists::{
    add_track_to_playlist_command, create_playlist_command, delete_playlist_command,
    list_playlist_tracks_command, list_playlists_command, remove_track_from_playlist_command,
};
use commands::radio::{fetch_radio_stations, play_radio_stream};
use commands::reveal::show_in_file_manager;
use commands::window::{close_app, toggle_main_and_miniplayer};
use tauri::Manager;

/// Makes sure the shared VasakOS configuration directory exists.
///
/// The config-manager plugin watches it and fails initialisation if it is
/// missing, which aborts startup: on a machine where nothing had created
/// `~/.config/vasak` yet, the player panicked before opening a window.
fn ensure_vasak_config_dir() {
    // Through `dirs` and filtered to an absolute path: any value was accepted,
    // including the empty string and any relative path, which the spec says to
    // ignore. A directory is created right below, so a relative base made it
    // under the process's working directory instead of the user's config.
    let Some(base) = dirs::config_dir().filter(|base| base.is_absolute()) else {
        return;
    };

    let _ = std::fs::create_dir_all(base.join("vasak"));
}

/// Dónde viven las traducciones.
///
/// El plugin de i18n sólo prueba rutas relativas al ejecutable y al directorio
/// de trabajo, y ninguna de esas existe cuando el binario está instalado en
/// `/usr/bin` — un build empaquetado mostraría las claves crudas. Resolverla
/// acá y pasarla explícitamente cubre el árbol de desarrollo y la ubicación
/// instalada. Es el mismo patrón que usa vasak-settings.
fn locales_dir() -> Option<String> {
    let candidates = [
        std::path::PathBuf::from("locales"),
        std::path::PathBuf::from("src-tauri/locales"),
        std::path::PathBuf::from("/usr/share/vasak-resonance/locales"),
    ];

    candidates
        .into_iter()
        .find(|path| path.is_dir())
        .map(|path| path.to_string_lossy().into_owned())
}

/// Elige el idioma inicial según el de la sesión, con español por omisión:
/// es el idioma con el que la interfaz venía escrita antes de ser traducible.
fn default_locale() -> String {
    let raw = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();

    let code = raw
        .split('.')
        .next()
        .unwrap_or_default()
        .split('_')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();

    if code == "en" {
        "en".to_string()
    } else {
        "es".to_string()
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    ensure_vasak_config_dir();

    tauri::Builder::default()
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_config_manager::init())
        .plugin(tauri_plugin_i18n_vsk::init_with_path(
            Some(default_locale()),
            locales_dir(),
        ))
        // Sólo para que «Copiar», «Cortar» y «Pegar» del menú hagan de verdad lo
        // que dicen: el motor del navegador no da acceso al portapapeles desde
        // la página.
        .plugin(tauri_plugin_clipboard_manager::init())
        // El diario del sistema, con el nombre de esta aplicación. Va **primero**
        // de todos los plugins: instala el gancho de pánico, y un pánico mientras
        // arranca otro plugin es de los más probables y de los que menos rastro
        // dejan — sin esto sólo queda un volcado de núcleo sin símbolos.
        .plugin(tauri_plugin_vsk_journal::init())
        // Una sola copia de Resonance por sesión. Abrir una canción con el
        // reproductor ya corriendo —el «abrir con» del gestor, o
        // `vasak-resonance cancion.flac`— la reproduce en la instancia viva en
        // lugar de levantar un segundo WebKit con otra salida de audio al lado.
        // Va **después** del diario aunque el plugin sugiera registrarlo
        // primero: lo que se gana adelantándolo —que el segundo proceso salga
        // unos milisegundos antes— no compensa perder el rastro de un pánico
        // ocurrido justo ahí. El pegamento vive en `instancia_unica`.
        .plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            instancia_unica::traer_al_frente_y_reproducir(app, argv, std::path::Path::new(&cwd));
        }))
        .plugin(tauri_plugin_vsk_contextual_menu::init())
        .plugin(tauri_plugin_vicons::init())
        .setup(move |app| {
            let audio_state = AudioState::new(app.handle().clone());
            #[cfg(target_os = "linux")]
            mpris::start_mpris_service(app.handle().clone(), audio_state.clone());

            // El icono de la bandeja, con el mismo mando que MPRIS: lo que hace
            // el menú y lo que hace el panel es la misma llamada.
            #[cfg(target_os = "linux")]
            bandeja::iniciar(app.handle().clone(), audio_state.clone());

            // El mini reproductor se muda a una superficie de capa antes de
            // mostrarse nunca: ver `layer_shell`. Si no se puede, queda como
            // ventana común y lo acomoda Wayfire al mostrarlo.
            #[cfg(target_os = "linux")]
            if let Some(mini_window) = app.get_webview_window(layer_shell::MINI_PLAYER_LABEL) {
                if let Err(error) = layer_shell::mount_mini_player(&mini_window) {
                    eprintln!(
                        "[layer_shell] el mini reproductor queda como ventana común: {error}"
                    );
                }
            }

            app.manage(modos::ModosDeReproduccion::nuevo());

            remote_control::start_remote_control_service(app.handle().clone(), audio_state.clone());
            app.manage(audio_state.clone());

            // La presencia en Discord: el hilo arranca acá y se queda
            // esperando. Si no hay identificador configurado no arranca
            // nada y la aplicación no se entera.
            app.manage(discord::DiscordPresence::iniciar());

            // El reproductor vivo, para la cola de `instancia_unica`: desde acá
            // atiende las rutas que mande cualquier segunda invocación (incluso
            // una que haya llegado mientras `setup` todavía corría).
            instancia_unica::registrar_estado(audio_state.clone());

            // El audio pasado por argumento en el arranque en frío. Usa el mismo
            // resolvedor y la misma cola que la segunda instancia (ver
            // `instancia_unica`), así abrir desde la terminal y abrir con el
            // reproductor ya corriendo se comportan igual. Las rutas relativas se
            // resuelven contra el directorio del proceso.
            let base = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            if let Some(ruta) = instancia_unica::primer_audio(std::env::args().skip(1), &base) {
                instancia_unica::encolar_reproduccion(ruta);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            scan_music_folders,
            scan_default_music_folder,
            list_library_tracks,
            save_library_track,
            search_library_tracks,
            handle_dropped_file,
            play_file,
            pause,
            stop,
            resume,
            seek,
            set_volume,
            get_playback_snapshot,
            set_next_track,
            set_crossfade,
            fetch_lyrics,
            fetch_album_cover_command,
            create_playlist_command,
            list_playlists_command,
            delete_playlist_command,
            add_track_to_playlist_command,
            remove_track_from_playlist_command,
            list_playlist_tracks_command,
            fetch_radio_stations,
            play_radio_stream,
            toggle_main_and_miniplayer,
            close_app,
            show_in_file_manager,
            commands::discord::update_discord_presence,
            commands::discord::discord_presence_activa,
            commands::lastfm::lastfm_status,
            commands::lastfm::lastfm_start_authorization,
            commands::lastfm::lastfm_finish_authorization,
            commands::lastfm::lastfm_disconnect,
            commands::lastfm::lastfm_set_scrobble_remote,
            commands::modos::set_playback_modes,
            commands::discord::clear_discord_presence,
            commands::webkit::tune_webview,
            commands::subsonic::subsonic_status,
            commands::subsonic::subsonic_connect,
            commands::subsonic::subsonic_disconnect,
            commands::subsonic::subsonic_get_albums,
            commands::subsonic::subsonic_get_album,
            commands::subsonic::subsonic_search,
            commands::subsonic::subsonic_play_song,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app, evento| {
            // Salir sin limpiar deja el perfil diciendo que seguís escuchando
            // algo que ya no suena, hasta que Discord se cierre.
            if matches!(
                evento,
                tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
            ) {
                if let Some(presencia) = app.try_state::<discord::DiscordPresence>() {
                    presencia.cerrar();
                }
            }
        });
}
