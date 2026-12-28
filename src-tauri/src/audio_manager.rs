use rodio::{OutputStream, OutputStreamHandle, Sink, Source};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

use crate::audio::extract_now_playing_metadata_with_cover_cache;
use crate::structs::{NowPlayingMetadata, PlaybackProgressEvent, RemotePlayback};

#[derive(Debug, Clone, Copy, Default)]
struct RuntimeStatus {
    has_track: bool,
    is_paused: bool,
}

enum AudioCommand {
    PlayFile {
        file_path: String,
        seek_to: Option<u64>,
        respond_to: Sender<Result<(), String>>,
    },
    PlayStream {
        url: String,
        station_name: String,
        respond_to: Sender<Result<(), String>>,
    },
    /// Una pista de un servidor remoto (Subsonic): se transmite como la radio,
    /// pero con los metadatos y la duración que el servidor ya dio, así que la
    /// barra de progreso y el «suena ahora» dicen la verdad.
    PlayRemote {
        track: Box<RemotePlayback>,
        respond_to: Sender<Result<(), String>>,
    },
    Pause {
        respond_to: Sender<Result<(), String>>,
    },
    Stop {
        respond_to: Sender<Result<(), String>>,
    },
    Resume {
        respond_to: Sender<Result<(), String>>,
    },
    Seek {
        second: u64,
        respond_to: Sender<Result<(), String>>,
    },
    SetVolume {
        volume: f32,
        respond_to: Sender<Result<(), String>>,
    },
    /// How long tracks overlap, in seconds. Zero turns the overlap off.
    SetCrossfade {
        seconds: f32,
        respond_to: Sender<Result<(), String>>,
    },
    /// Which track follows the current one, so the fade can be prepared without
    /// a round trip to the frontend.
    ///
    /// The queue lives in the Vue store, not here, so the backend cannot look
    /// the next track up on its own — and a crossfade has to have the next
    /// decoder already running before the current track ends.
    SetNextTrack {
        file_path: Option<String>,
        respond_to: Sender<Result<(), String>>,
    },
    Shutdown,
}

/// How long two tracks overlap out of the box.
///
/// Settable per person: four seconds is right for a shuffled library and wrong
/// for a record that segues — a live album, a DJ set, one movement running into
/// the next — where any overlap destroys the join the musicians intended. Zero
/// turns it off, which is why this is a default and not a constant.
const DEFAULT_CROSSFADE: Duration = Duration::from_secs(4);

/// Longest overlap that can be configured.
///
/// Bounded because the fade holds two decoders and, past a point, stops being a
/// transition and becomes a mashup.
const MAX_CROSSFADE: Duration = Duration::from_secs(12);

/// How often the audio thread wakes with nothing to do.
const IDLE_TICK: Duration = Duration::from_millis(500);

/// How often the volume ramp is stepped while a crossfade runs.
///
/// The idle loop wakes twice a second, which is far too coarse for a fade —
/// eight steps over four seconds is audible as stairs. 25 ms gives 160 steps,
/// smooth to the ear and still nothing next to the cost of decoding.
const FADE_TICK: Duration = Duration::from_millis(25);

/// Margen por debajo de la duración conocida para tomar el fin de una pista
/// remota como un corte de red y no como un fin normal.
///
/// Absorbe el desfase habitual entre la duración que declara el servidor y lo
/// que de verdad dura el audio (metadatos redondeados, un par de cuadros de
/// más o de menos): una pista que terminó a menos de esto del final se cuenta
/// como terminada; una que quedó más corta, como cortada. Ver
/// [`es_corte_remoto`].
const TOLERANCIA_CORTE: Duration = Duration::from_secs(5);

/// Si una pista remota terminó por un corte de red en vez de llegar al final.
///
/// Una pista remota llega por una tubería de ffmpeg; cuando ffmpeg sale, el
/// sink se vacía y el bucle la da por terminada. Pero el código de salida de
/// ffmpeg no distingue el fin normal del corte: al escribir a una tubería el
/// multiplexor cierra bien lo que alcanzó y ffmpeg sale con cero igual (se
/// verificó con ffmpeg 9.1). La señal fiable es la posición: una pista remota
/// de duración conocida que se cortó dejó de sonar mucho antes del final.
///
/// La `position` es el audio reproducido de verdad ([`played_seconds`]), no el
/// reloj de pared: así un tramo de red lenta antes del corte no empuja la
/// posición hasta el final y hace pasar por «terminada» una pista corta.
///
/// Sólo aplica a pistas remotas de duración conocida (`is_remote`): una radio
/// no tiene final, y un archivo local no se corta por red. `reconnect`
/// (ver [`AudioManager::remote_concat_script`]) ya retoma los cortes
/// recuperables; esto atrapa los que no —el servidor que se fue, o un stream
/// transcodificado sin `Range` que no se puede retomar—.
fn es_corte_remoto(is_remote: bool, position: Duration, duration: Option<Duration>) -> bool {
    match duration {
        Some(dur) if is_remote && dur > TOLERANCIA_CORTE => position + TOLERANCIA_CORTE < dur,
        _ => false,
    }
}

/// Segundos de audio reproducido a partir de las muestras que rodio consumió.
///
/// Las muestras van intercaladas por canal, así que un segundo son
/// `sample_rate * channels`. Sin geometría válida (cero) no hay forma de medir:
/// devuelve cero. Con una duración conocida de más de cinco segundos,
/// `es_corte_remoto` lee esa posición cero como un corte —lo conservador:
/// avisar en vez de pasar por terminada una pista que no se pudo medir—.
fn played_seconds(samples: u64, channels: u16, sample_rate: u32) -> Duration {
    let per_second = sample_rate as u64 * channels as u64;
    if per_second == 0 {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(samples as f64 / per_second as f64)
}

/// Escribe una línea de diagnóstico si `VASAK_RESONANCE_TRACE` está puesta.
fn traza(mensaje: &str) {
    if std::env::var_os("VASAK_RESONANCE_TRACE").is_none() {
        return;
    }
    // `writeln!` y no `eprintln!`: la macro paniquea si la escritura falla —una
    // tubería cerrada alcanza— y esto corre en el hilo de audio, donde un panic
    // se lleva puesta la reproducción. Acá un fallo se ignora.
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "[cruce] {mensaje}");
}

/// Ceiling on the per-path cover cache.
///
/// The cache held every cover ever decoded, as base64, for the life of the
/// process: playing through a large library was an unbounded climb in memory.
/// Small because it exists to stop re-decoding the *same* track on seek and
/// replay, not to be a library-wide store.
const COVER_CACHE_LIMIT: usize = 64;

#[derive(Clone)]
pub struct AudioState {
    command_tx: Arc<Mutex<Sender<AudioCommand>>>,
    runtime_status: Arc<Mutex<RuntimeStatus>>,
    playback_snapshot: Arc<Mutex<PlaybackProgressEvent>>,
}

impl AudioState {
    pub fn new(app_handle: AppHandle) -> Self {
        let (command_tx, command_rx) = mpsc::channel::<AudioCommand>();
        let playback_snapshot = Arc::new(Mutex::new(PlaybackProgressEvent::default()));
        let playback_snapshot_for_thread = Arc::clone(&playback_snapshot);

        thread::spawn(move || {
            run_audio_loop(app_handle, command_rx, playback_snapshot_for_thread);
        });

        Self {
            command_tx: Arc::new(Mutex::new(command_tx)),
            runtime_status: Arc::new(Mutex::new(RuntimeStatus::default())),
            playback_snapshot,
        }
    }

    pub fn play_file(&self, file_path: String, seek_to: Option<u64>) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::PlayFile {
            file_path,
            seek_to,
            respond_to: tx,
        })?;
        let response = rx
            .recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?;

        if response.is_ok() {
            self.update_runtime_status(true, false)?;
        }

        response
    }

    pub fn play_stream(&self, url: String, station_name: String) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::PlayStream {
            url,
            station_name,
            respond_to: tx,
        })?;
        let response = rx
            .recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?;

        if response.is_ok() {
            self.update_runtime_status(true, false)?;
        }

        response
    }

    /// Reproduce una pista de un servidor remoto, con sus metadatos.
    pub fn play_remote(&self, track: RemotePlayback) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::PlayRemote {
            track: Box::new(track),
            respond_to: tx,
        })?;
        let response = rx
            .recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?;

        if response.is_ok() {
            self.update_runtime_status(true, false)?;
        }

        response
    }

    /// Sets how long tracks overlap, in seconds. Zero turns the overlap off.
    pub fn set_crossfade(&self, seconds: f32) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::SetCrossfade {
            seconds,
            respond_to: tx,
        })?;
        rx.recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?
    }

    /// Tells the audio thread which track follows, so it can start the overlap
    /// on its own. `None` means the current track is the last one.
    ///
    /// Fire-and-forget from the caller's point of view: it is a hint, and a
    /// failure to deliver it costs a crossfade, not a track.
    pub fn set_next_track(&self, file_path: Option<String>) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::SetNextTrack {
            file_path,
            respond_to: tx,
        })?;
        rx.recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?
    }

    pub fn pause(&self) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::Pause { respond_to: tx })?;
        let response = rx
            .recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?;

        if response.is_ok() {
            self.update_runtime_status(true, true)?;
        }

        response
    }

    pub fn resume(&self) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::Resume { respond_to: tx })?;
        let response = rx
            .recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?;

        if response.is_ok() {
            self.update_runtime_status(true, false)?;
        }

        response
    }

    pub fn stop(&self) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::Stop { respond_to: tx })?;
        let response = rx
            .recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?;

        if response.is_ok() {
            self.update_runtime_status(false, false)?;
        }

        response
    }

    pub fn shutdown(&self) -> Result<(), String> {
        self.send(AudioCommand::Shutdown)?;
        Ok(())
    }

    pub fn seek(&self, second: u64) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::Seek {
            second,
            respond_to: tx,
        })?;
        rx.recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?
    }

    pub fn set_volume(&self, volume: f32) -> Result<(), String> {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        self.send(AudioCommand::SetVolume {
            volume,
            respond_to: tx,
        })?;
        rx.recv()
            .map_err(|_| "No se recibió respuesta del hilo de audio".to_string())?
    }

    pub fn play_pause_toggle(&self) -> Result<(), String> {
        let status = self
            .runtime_status
            .lock()
            .map_err(|_| "No se pudo leer estado de reproducción".to_string())?
            .to_owned();

        if !status.has_track {
            return Err("No hay ninguna canción cargada".to_string());
        }

        if status.is_paused {
            self.resume()
        } else {
            self.pause()
        }
    }

    pub fn play(&self) -> Result<(), String> {
        match self.playback_status()? {
            "Paused" => self.resume(),
            _ => Ok(()),
        }
    }

    pub fn playback_status(&self) -> Result<&'static str, String> {
        let status = self
            .runtime_status
            .lock()
            .map_err(|_| "No se pudo leer estado de reproducción".to_string())?
            .to_owned();

        if !status.has_track {
            Ok("Stopped")
        } else if status.is_paused {
            Ok("Paused")
        } else {
            Ok("Playing")
        }
    }

    pub fn playback_snapshot(&self) -> Result<PlaybackProgressEvent, String> {
        self.playback_snapshot
            .lock()
            .map_err(|_| "No se pudo leer el snapshot de reproducción".to_string())
            .map(|snapshot| snapshot.clone())
    }

    fn send(&self, command: AudioCommand) -> Result<(), String> {
        let command_tx = self
            .command_tx
            .lock()
            .map_err(|_| "No se pudo acceder al canal de audio".to_string())?;

        command_tx
            .send(command)
            .map_err(|_| "No se pudo enviar comando al hilo de audio".to_string())
    }

    fn update_runtime_status(&self, has_track: bool, is_paused: bool) -> Result<(), String> {
        let mut status = self
            .runtime_status
            .lock()
            .map_err(|_| "No se pudo actualizar estado de reproducción".to_string())?;
        status.has_track = has_track;
        status.is_paused = is_paused;
        Ok(())
    }
}

/// Rodio source backed by a channel of PCM (f32) chunks produced by a decoder
/// thread. Used for all playback (local files and radio) so audio is streamed,
/// never fully decoded into memory.
struct StreamSource {
    rx: mpsc::Receiver<Vec<f32>>,
    current: Vec<f32>,
    pos: usize,
    channels: u16,
    sample_rate: u32,
    /// Muestras que rodio ya tiró de esta fuente para reproducir, el audio de
    /// verdad consumido. Es la base de [`Playback::played_duration`], que mide
    /// cuánto se escuchó sin contar el tiempo que la red estuvo trabada. Se
    /// suma por bloque al rellenar: ir muestra por muestra sería un atómico por
    /// cada una (decenas de miles por segundo) para una resolución que no hace
    /// falta —el margen del corte es de segundos—.
    played_samples: Arc<AtomicU64>,
}

impl Iterator for StreamSource {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.pos >= self.current.len() {
            match self.rx.recv() {
                Ok(v) => {
                    self.played_samples
                        .fetch_add(v.len() as u64, Ordering::Relaxed);
                    self.current = v;
                    self.pos = 0;
                }
                Err(_) => return None,
            }
            if self.current.is_empty() {
                return None;
            }
        }
        let v = self.current[self.pos];
        self.pos += 1;
        Some(v)
    }
}

impl Source for StreamSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// Everything one decoded track needs: its ffmpeg process, the thread pumping
/// PCM out of it, and the sink playing it.
///
/// This exists so two can be alive at once during a crossfade. The abort flag
/// is **per playback** for the same reason: it used to be one flag on the
/// manager, and with two streams running, tearing down the outgoing track
/// would have stopped the incoming one's decoder mid-fade.
struct Playback {
    sink: Sink,
    child: std::process::Child,
    decoder: Option<thread::JoinHandle<()>>,
    active: Arc<AtomicBool>,
    /// Compartido con la `StreamSource`: las muestras que rodio ya reprodujo.
    played_samples: Arc<AtomicU64>,
    channels: u16,
    sample_rate: u32,
}

impl Playback {
    /// Cuánto audio se escuchó de verdad, por las muestras que rodio tiró de la
    /// fuente, **sin** contar el tiempo que la red estuvo trabada reconectando.
    ///
    /// El reloj de pared (`started_at.elapsed()`) sigue corriendo mientras
    /// ffmpeg reintenta y el sink se vacía, así que usarlo para decidir si una
    /// pista remota se cortó daría un falso «terminó» cuando un tramo de red
    /// lenta empuja la posición hasta el final estando el audio corto. Las
    /// muestras consumidas no: sólo avanzan cuando suena audio. Cuando el sink
    /// queda vacío (`drained`), esto equivale a todo el audio que ffmpeg llegó
    /// a entregar.
    fn played_duration(&self) -> Duration {
        let samples = self.played_samples.load(Ordering::Relaxed);
        played_seconds(samples, self.channels, self.sample_rate)
    }

    /// Kills ffmpeg and joins the decoder thread.
    fn shutdown(mut self) {
        self.active.store(false, Ordering::SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.decoder.take() {
            let _ = handle.join();
        }
        self.sink.stop();
    }

    /// Whether ffmpeg has exited and every decoded sample has been played.
    fn drained(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_))) && self.sink.empty()
    }
}

/// Mata el proceso y lo cosecha (`wait`) para que no quede de zombi. Rust no
/// hace `wait` al soltar un `Child`, así que un ffmpeg ya lanzado seguiría
/// ocupando una entrada en la tabla de procesos hasta que cierre la app.
fn reap_child(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Cuida el `Child` de ffmpeg entre el `spawn` y el momento en que pasa a
/// manos de `Playback`. Si se suelta antes de `into_inner` —porque algún `?`
/// del arranque (escritura del stdin, lectura de la cabecera WAV, creación del
/// sink) cortó— lo mata y lo cosecha en su `drop`. En el camino feliz,
/// `into_inner` se lleva el `Child` y el `drop` no hace nada.
struct ReapGuard(Option<std::process::Child>);

impl ReapGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }

    /// Entrega el `Child` y desarma el guard: a partir de acá el `drop` no
    /// cosecha nada.
    fn into_inner(mut self) -> std::process::Child {
        self.0.take().expect("el Child sólo se saca una vez")
    }
}

impl std::ops::Deref for ReapGuard {
    type Target = std::process::Child;

    fn deref(&self) -> &Self::Target {
        self.0
            .as_ref()
            .expect("el Child está presente hasta into_inner")
    }
}

impl std::ops::DerefMut for ReapGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
            .as_mut()
            .expect("el Child está presente hasta into_inner")
    }
}

impl Drop for ReapGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            reap_child(&mut child);
        }
    }
}

/// A crossfade in flight.
struct Fade {
    started_at: Instant,
    /// The volume both sides are scaled against, captured at the start so a
    /// mid-fade volume change does not fight the ramp.
    volume: f32,
    /// Captured at the start too: changing the setting while two tracks are
    /// overlapping would otherwise move the finish line mid-ramp, and a fade
    /// shortened underneath itself jumps straight to silence.
    duration: Duration,
}

impl Fade {
    /// How far along the fade is, from 0.0 to 1.0.
    fn progress(&self) -> f32 {
        let total = self.duration.as_secs_f32();
        if total <= 0.0 {
            return 1.0;
        }
        (self.started_at.elapsed().as_secs_f32() / total).clamp(0.0, 1.0)
    }
}

/// Equal-power gains for the outgoing and incoming track at `t` in 0.0..=1.0.
///
/// Returns `(outgoing, incoming)`.
///
/// The issue proposed linear ramps (ffmpeg's `c1=tri`), but crossfading two
/// uncorrelated signals linearly makes the sum dip about 3 dB in the middle —
/// audible as a slump exactly where the acceptance criteria ask for "no volume
/// drops". Quarter-sine gains satisfy cos²+sin²=1, so the summed power is
/// constant across the whole overlap.
fn equal_power_gains(t: f32) -> (f32, f32) {
    let angle = t.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2;
    (angle.cos(), angle.sin())
}

struct AudioManager {
    _stream: OutputStream,
    stream_handle: OutputStreamHandle,
    /// The track being listened to. During a crossfade this is already the
    /// *incoming* one: the queue advances when the fade starts, not when the
    /// old track finally goes quiet.
    current: Option<Playback>,
    /// The track on its way out. Only set while a crossfade runs.
    outgoing: Option<Playback>,
    fade: Option<Fade>,
    /// What to crossfade into, as told by the frontend.
    next_track: Option<PathBuf>,
    /// Zero means tracks follow one another without overlapping.
    crossfade: Duration,
    /// El último motivo por el que no se cruzó, para no repetirlo.
    ///
    /// `maybe_start_fade` corre en cada vuelta del bucle, así que un motivo que
    /// no cambia llenaba el registro con la misma línea dos veces por segundo
    /// —123 idénticas en una prueba— y escribía en el hilo de audio para nada.
    ultimo_motivo: Option<&'static str>,
    /// What is loaded: a file path, or a station URL when `stream_url` is set.
    ///
    /// Radio used to leave this empty, and every transport method starts by
    /// checking it — so pause, resume and the play/pause state were all dead
    /// while a station played.
    current_path: Option<PathBuf>,
    /// Set only for radio; a live stream cannot be sought and pausing it has to
    /// tear the connection down rather than accumulate stale audio.
    stream_url: Option<String>,
    /// Una pista remota (Subsonic) es finita: pausa, reanuda y termina como un
    /// archivo local —el sink frena a ffmpeg por contrapresión y conserva la
    /// posición—, así que no lleva `stream_url`. Lo único que no se puede es
    /// avanzar/retroceder sobre una tubería, y para eso está esta bandera: marca
    /// la reproducción remota para que `seek` la rechace. Ver `play_remote_blocking`.
    is_remote_stream: bool,
    /// Shared rather than owned: this is handed to every progress tick, and it
    /// carries the base64 cover. See `PlaybackProgressEvent::now_playing`.
    current_metadata: Option<Arc<NowPlayingMetadata>>,
    cover_cache_by_path: HashMap<String, Option<String>>,
    dominant_color_cache_by_path: HashMap<String, Option<String>>,
    /// La tapa que está al lado de los archivos, por carpeta.
    ///
    /// Por carpeta y no por archivo: un disco de veinte temas comparte una sola
    /// imagen, y sin esto se la leería y decodificaría veinte veces.
    tapa_por_carpeta: crate::audio::TapaPorCarpeta,
    current_duration: Option<Duration>,
    started_at: Option<Instant>,
    paused_position: Duration,
    is_paused: bool,
    volume: f32,
}

impl AudioManager {
    fn new() -> Result<Self, String> {
        let (stream, stream_handle) = OutputStream::try_default()
            .map_err(|e| format!("No se pudo inicializar salida de audio: {e}"))?;

        Ok(Self {
            _stream: stream,
            stream_handle,
            current: None,
            outgoing: None,
            fade: None,
            next_track: None,
            crossfade: DEFAULT_CROSSFADE,
            ultimo_motivo: None,
            current_path: None,
            stream_url: None,
            is_remote_stream: false,
            current_metadata: None,
            cover_cache_by_path: HashMap::new(),
            dominant_color_cache_by_path: HashMap::new(),
            tapa_por_carpeta: crate::audio::TapaPorCarpeta::new(),
            current_duration: None,
            started_at: None,
            paused_position: Duration::from_secs(0),
            is_paused: false,
            volume: 1.0,
        })
    }

    fn play_file(&mut self, file_path: String, seek_to: Option<u64>) -> Result<(), String> {
        let path = PathBuf::from(file_path);
        if !path.exists() || !path.is_file() {
            return Err("El archivo no existe o no es válido".to_string());
        }
        let canonical_path = std::fs::canonicalize(&path).unwrap_or(path);

        // Duration/metadata come from tags — the file is streamed, not decoded
        // into memory.
        let metadata = extract_now_playing_metadata_with_cover_cache(
            &canonical_path,
            &mut self.cover_cache_by_path,
            &mut self.dominant_color_cache_by_path,
            &mut self.tapa_por_carpeta,
        )
        .ok();
        let total_dur = metadata.as_ref().map(|m| m.duration_seconds).unwrap_or(0);
        let target = if total_dur > 0 {
            seek_to.unwrap_or(0).min(total_dur)
        } else {
            seek_to.unwrap_or(0)
        };

        // An explicit play replaces everything, fade included: the person asked
        // for this track now, not blended into whatever was going out.
        self.shutdown_all();
        let playback = self.spawn_playback(
            &Self::file_ffmpeg_args(&canonical_path, target),
            self.volume,
            None,
        )?;

        self.current = Some(playback);
        self.current_path = Some(canonical_path);
        self.stream_url = None;
        self.is_remote_stream = false;
        self.current_metadata = metadata.map(Arc::new);
        self.trim_caches();
        self.current_duration = Some(Duration::from_secs(total_dur));
        self.started_at = Some(Instant::now());
        self.paused_position = Duration::from_secs(target);
        self.is_paused = false;
        Ok(())
    }

    /// ffmpeg args to stream a local file to stdout as PCM f32 WAV, seeking to
    /// `seek_secs` first (fast input seeking).
    fn file_ffmpeg_args(path: &Path, seek_secs: u64) -> Vec<String> {
        let mut args: Vec<String> = vec!["-v".into(), "quiet".into()];
        if seek_secs > 0 {
            args.push("-ss".into());
            args.push(seek_secs.to_string());
        }
        args.push("-i".into());
        args.push(path.to_string_lossy().to_string());
        for a in ["-f", "wav", "-acodec", "pcm_f32le", "pipe:1"] {
            args.push(a.to_string());
        }
        args
    }

    /// Escribe `payload` en la entrada estándar `stdin` del proceso y la cierra
    /// al salir (su `drop`): ffmpeg ve el EOF del script y recién ahí abre la
    /// URL. Separado de `spawn_playback` para probar el camino de escritura sin
    /// ffmpeg real.
    fn write_stdin_payload(mut stdin: impl std::io::Write, payload: &str) -> Result<(), String> {
        stdin
            .write_all(payload.as_bytes())
            .map_err(|e| format!("Error al enviar la entrada a ffmpeg: {e}"))
    }

    /// Spawn ffmpeg with `args`, stream its PCM output through a decoder thread
    /// into a fresh sink, and swap it in. A bounded channel provides backpressure
    /// so ffmpeg is paced to playback speed instead of buffering the whole file;
    /// the `streaming_active` flag makes the decoder abortable. Returns the child
    /// and the decoder thread handle.
    ///
    /// `stdin_payload`, cuando viene, se escribe en la entrada estándar del
    /// hijo y se cierra enseguida. Así la lista de entrada de un stream (con la
    /// URL firmada) viaja por una tubería y no por el argv, donde cualquier
    /// proceso local la leería en `/proc/<pid>/cmdline`. La reproducción de un
    /// archivo no lleva payload y deja stdin como estaba.
    fn spawn_playback(
        &self,
        args: &[String],
        volume: f32,
        stdin_payload: Option<&str>,
    ) -> Result<Playback, String> {
        let child = std::process::Command::new("ffmpeg")
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .stdin(if stdin_payload.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::inherit()
            })
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    "ffmpeg no está instalado. Instálelo para reproducir audio (ej: sudo pacman -S ffmpeg)".to_string()
                } else {
                    format!("Error al ejecutar ffmpeg: {e}")
                }
            })?;

        // Desde acá, cualquier `?` que corte el arranque tiene que matar y
        // cosechar ffmpeg antes de soltarlo; el guard lo garantiza incluso con
        // el `?`. `into_inner`, más abajo, lo desarma al entregar el `Child`.
        let mut child = ReapGuard::new(child);

        // La lista de entrada (con la URL firmada) se entrega por stdin y se
        // cierra al toque: `/proc/<pid>/cmdline` sólo muestra `pipe:0`. El
        // script es chico —entra en el buffer de la tubería—, así que la
        // escritura no se traba contra la lectura de stdout de más abajo.
        if let Some(payload) = stdin_payload {
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| "No se pudo obtener stdin de ffmpeg".to_string())?;
            Self::write_stdin_payload(stdin, payload)?;
        }

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "No se pudo obtener stdout de ffmpeg".to_string())?;
        let mut reader = std::io::BufReader::new(stdout);
        let (channels, sample_rate) = Self::read_wav_header(&mut reader)?;

        let active = Arc::new(AtomicBool::new(true));
        let active_for_thread = active.clone();
        // ~32 chunks of up to 64 KiB ≈ a few seconds of audio buffered.
        let (pcm_tx, pcm_rx) = mpsc::sync_channel::<Vec<f32>>(32);

        let decoder_handle = thread::spawn(move || {
            let active = active_for_thread;
            let mut buf = [0u8; 65536];
            'read: loop {
                if !active.load(Ordering::SeqCst) {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let samples: Vec<f32> = buf[..n / 4 * 4]
                            .chunks_exact(4)
                            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                            .collect();
                        // Backpressure with an abort check so stop() never blocks.
                        let mut pending = samples;
                        loop {
                            match pcm_tx.try_send(pending) {
                                Ok(()) => break,
                                Err(mpsc::TrySendError::Full(s)) => {
                                    if !active.load(Ordering::SeqCst) {
                                        break 'read;
                                    }
                                    pending = s;
                                    thread::sleep(Duration::from_millis(5));
                                }
                                Err(mpsc::TrySendError::Disconnected(_)) => break 'read,
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let played_samples = Arc::new(AtomicU64::new(0));
        let source = StreamSource {
            rx: pcm_rx,
            current: Vec::new(),
            pos: 0,
            channels,
            sample_rate,
            played_samples: played_samples.clone(),
        };
        let sink = Sink::try_new(&self.stream_handle)
            .map_err(|e| format!("No se pudo crear sink: {e}"))?;
        sink.set_volume(volume);
        sink.append(source);
        sink.play();

        Ok(Playback {
            sink,
            child: child.into_inner(),
            decoder: Some(decoder_handle),
            active,
            played_samples,
            channels,
            sample_rate,
        })
    }

    /// Tears down every playing track. Used by stop, and before starting a new
    /// track outright — as opposed to fading into one.
    fn shutdown_all(&mut self) {
        if let Some(playback) = self.current.take() {
            playback.shutdown();
        }
        if let Some(playback) = self.outgoing.take() {
            playback.shutdown();
        }
        self.fade = None;
    }

    /// Ends a crossfade early, keeping the incoming track at full volume.
    ///
    /// Called by anything that redefines what "now" means — a manual skip, a
    /// seek, a stop. Without it the ramp would keep running against a track
    /// that is no longer the one fading in.
    fn cancel_fade(&mut self) {
        if let Some(playback) = self.outgoing.take() {
            playback.shutdown();
        }
        self.fade = None;
        if let Some(playback) = self.current.as_ref() {
            playback.sink.set_volume(self.volume);
        }
    }

    /// Bounds the cover caches.
    ///
    /// Called after every insert. Clearing wholesale rather than evicting the
    /// oldest entry: there is no access order recorded, and the cache only
    /// exists to make a seek or an immediate replay cheap, so losing it costs
    /// one re-decode.
    fn trim_caches(&mut self) {
        if self.cover_cache_by_path.len() > COVER_CACHE_LIMIT {
            self.cover_cache_by_path.clear();
            self.dominant_color_cache_by_path.clear();
            // Y la de carpetas con ellas: hay una entrada por carpeta, o sea
            // menos que por archivo, pero cada una puede llevar una imagen
            // entera en base64.
            self.tapa_por_carpeta.clear();
        }
    }

    /// ffmpeg args to pull a live stream to stdout as PCM f32 WAV.
    ///
    /// La URL firmada **no** va acá: en el argv la vería cualquier proceso
    /// local por `/proc/<pid>/cmdline`. En su lugar ffmpeg lee la lista de
    /// entrada (el demuxer `concat`) por stdin —`pipe:0`, que `/proc` no
    /// expone— y es ffmpeg quien abre la URL. La arma
    /// [`Self::stream_concat_script`]. El `-protocol_whitelist` acota las
    /// entradas a red y tubería (nada de `file`/`data`), que es lo único que
    /// `concat` precisa acá.
    fn stream_ffmpeg_args() -> Vec<String> {
        [
            "-v",
            "quiet",
            "-f",
            "concat",
            "-safe",
            "0",
            "-protocol_whitelist",
            // `httpproxy` va para cuando hay `http_proxy` en el entorno: ffmpeg
            // enruta el http(s) por ese protocolo y, sin él, la radio y las
            // pistas remotas no suenan detrás de un proxy. `file`/`data` siguen
            // afuera a propósito.
            "pipe,http,https,tcp,tls,crypto,httpproxy",
            "-i",
            "pipe:0",
            "-f",
            "wav",
            "-acodec",
            "pcm_f32le",
            "pipe:1",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect()
    }

    /// Script del demuxer `concat` que se le pasa a ffmpeg por stdin para
    /// reproducir `url` sin que la URL toque el argv.
    ///
    /// El `rw_timeout` (tope de lectura/escritura de red, en microsegundos) va
    /// como directiva `option` **de la entrada**, no en el argv: a través de
    /// `concat` las opciones del argv no llegan a la conexión http anidada,
    /// pero la directiva `option` sí. Sin esto, un servidor que manda las
    /// cabeceras y después se calla trabaría `read_wav_header` en el hilo de
    /// audio y el loop no podría atender ni `Stop` ni otro `Play`. Cubre radio,
    /// reanudación y pista remota, que comparten este camino.
    ///
    /// La URL se encierra en comillas simples y cada `'` se escapa como
    /// `'\''`, como pide el tokenizador de `concat`, para que una URL con
    /// comillas no pueda cortar la línea ni inyectar directivas.
    ///
    /// El script de `concat` es por líneas: un carácter de control en la URL
    /// —un salto de línea o un retorno de carro— abriría una línea nueva y
    /// dejaría inyectar directivas (`option`, u otro `file` con otro
    /// protocolo), que las comillas no frenan. Una URL válida nunca los lleva
    /// (van percent-encoded), así que se rechaza de plano (fail closed).
    fn stream_concat_script(url: &str) -> Result<String, String> {
        if url.chars().any(char::is_control) {
            return Err("La URL del stream tiene caracteres de control inválidos".to_string());
        }
        let escaped = url.replace('\'', "'\\''");
        Ok(format!(
            "ffconcat version 1.0\nfile '{escaped}'\noption rw_timeout 15000000\n"
        ))
    }

    /// Como [`Self::stream_concat_script`], pero con reconexión automática, para
    /// una pista remota.
    ///
    /// Una pista remota pausada deja la conexión http ociosa: el sink frena a
    /// ffmpeg por contrapresión, ffmpeg deja de leer del socket, y un proxy
    /// inverso (`proxy_read_timeout`/`proxy_send_timeout` de nginx) o el propio
    /// servidor pueden cerrarla. Al reanudar, ffmpeg leía EOF y la pista se daba
    /// por terminada antes de tiempo. `reconnect` hace que ffmpeg vuelva a pedir
    /// desde el byte donde quedó (una petición con `Range`) en vez de rendirse.
    ///
    /// Esto **sirve cuando el servidor respeta `Range`** —que es el caso normal
    /// de Subsonic/Navidrome, que entregan el archivo original sin transcodificar
    /// cuando no se pide un formato—. La respuesta trae `Content-Range`, el
    /// handle de http queda como buscable, y `reconnect` solo retoma desde el
    /// byte donde quedó (verificado con ffmpeg 9.1: tras un corte a la mitad, la
    /// re-petición con `Range` recupera el archivo entero).
    ///
    /// **Va `reconnect` solo, sin `reconnect_streamed`, a propósito.** Con un
    /// stream sin `Range` (transcodificado en vivo) el handle queda como
    /// «streamed», y ahí `reconnect_streamed` reconectaría desde el byte 0: el
    /// servidor reenvía el archivo entero, ffmpeg lo decodifica de nuevo y el
    /// corte nunca llega al final —la pista se repetiría en vez de avisarse—.
    /// Sin esa opción, un corte sin `Range` termina en EOF y lo detecta
    /// [`Self::fue_corte_remoto`], que es lo que queremos. `reconnect_delay_max`
    /// acota cuánto reintenta contra un servidor caído antes de rendirse, para
    /// que el corte se avise pronto en vez de colgar el reintento hasta el tope
    /// por omisión (120 s).
    ///
    /// Las directivas van como `option` **de la entrada**, no en el argv: a
    /// través de `concat` las opciones del argv no llegan a la conexión http
    /// anidada, pero la directiva `option` sí (verificado con ffmpeg 9.1).
    fn remote_concat_script(url: &str) -> Result<String, String> {
        let base = Self::stream_concat_script(url)?;
        Ok(format!(
            "{base}option reconnect 1\noption reconnect_delay_max 2\n"
        ))
    }

    fn play_stream_blocking(&mut self, url: &str, station_name: &str) -> Result<(), String> {
        self.shutdown_all();

        let script = Self::stream_concat_script(url)?;
        let playback =
            self.spawn_playback(&Self::stream_ffmpeg_args(), self.volume, Some(&script))?;
        self.current = Some(playback);
        // The URL stands in for the path so the transport controls, the
        // play/pause state and the events all recognise that something is
        // loaded.
        self.current_path = Some(PathBuf::from(url));
        self.stream_url = Some(url.to_string());
        self.is_remote_stream = false;
        self.current_metadata = Some(Arc::new(NowPlayingMetadata {
            title: station_name.to_string(),
            artist: "Radio Stream".to_string(),
            album: String::new(),
            // Una emisora no es un disco: ni artista de álbum ni número de pista.
            album_artist: String::new(),
            track_no: 0,
            duration_seconds: 0,
            cover_data_url: None,
            dominant_color: None,
            path: url.to_string(),
        }));
        self.current_duration = None;
        self.started_at = Some(Instant::now());
        self.paused_position = Duration::from_secs(0);
        self.is_paused = false;
        Ok(())
    }

    /// Reproduce una pista remota: igual que un stream, pero con los metadatos
    /// que el servidor ya dio.
    ///
    /// La diferencia con la radio es que acá se conoce la duración, así que la
    /// barra de progreso se llena en vez de correr indefinida, y el «suena ahora»
    /// lleva el artista y el álbum de verdad —de ahí salen MPRIS, el scrobble y
    /// la portada— en lugar de «Radio Stream».
    fn play_remote_blocking(&mut self, track: &RemotePlayback) -> Result<(), String> {
        self.shutdown_all();

        let script = Self::remote_concat_script(&track.url)?;
        let playback =
            self.spawn_playback(&Self::stream_ffmpeg_args(), self.volume, Some(&script))?;
        self.current = Some(playback);
        // La identidad pública va en `current_path` (se publica: progreso, MPRIS).
        // La URL firmada ya cumplió al lanzar ffmpeg y **no se guarda**: así el
        // token no cruza a la ventana ni al bus, ni queda en la memoria del
        // reproductor. Una pista remota es finita, así que pausa, reanuda y
        // termina por el sink como un archivo local —no como la radio—: de ahí
        // `stream_url = None` y la bandera `is_remote_stream` (que sólo frena el
        // `seek`, imposible sobre una tubería). Ver [`RemotePlayback`].
        self.current_path = Some(PathBuf::from(&track.public_id));
        self.stream_url = None;
        self.is_remote_stream = true;
        self.current_metadata = Some(Arc::new(track.now_playing()));
        // Una duración de cero se trata como desconocida, igual que en la radio:
        // la barra corre sin fin en vez de quedar trabada en el cero.
        self.current_duration = if track.duration_seconds > 0 {
            Some(Duration::from_secs(track.duration_seconds))
        } else {
            None
        };
        self.started_at = Some(Instant::now());
        self.paused_position = Duration::from_secs(0);
        self.is_paused = false;
        Ok(())
    }

    fn read_wav_header<R: std::io::Read>(
        reader: &mut std::io::BufReader<R>,
    ) -> Result<(u16, u32), String> {
        let mut riff = [0u8; 12];
        reader
            .read_exact(&mut riff)
            .map_err(|e| format!("Error leyendo header WAV: {e}"))?;

        if &riff[..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
            return Err("ffmpeg no produjo un WAV válido".to_string());
        }

        let mut channels = 2u16;
        let mut sample_rate = 44100u32;

        loop {
            let mut chunk_id = [0u8; 4];
            let mut chunk_size_raw = [0u8; 4];

            reader
                .read_exact(&mut chunk_id)
                .map_err(|e| format!("Error leyendo chunk WAV: {e}"))?;
            reader
                .read_exact(&mut chunk_size_raw)
                .map_err(|e| format!("Error leyendo tamaño chunk: {e}"))?;

            let chunk_size = u32::from_le_bytes(chunk_size_raw) as usize;

            match &chunk_id {
                b"fmt " => {
                    let mut fmt_data = vec![0u8; chunk_size.max(16)];
                    reader
                        .read_exact(&mut fmt_data[..chunk_size.min(16)])
                        .map_err(|e| format!("Error leyendo fmt chunk: {e}"))?;
                    if chunk_size > 16 {
                        let mut skip = vec![0u8; chunk_size - 16];
                        reader
                            .read_exact(&mut skip)
                            .map_err(|e| format!("Error saltando fmt extra: {e}"))?;
                    }

                    channels = u16::from_le_bytes([fmt_data[2], fmt_data[3]]);
                    sample_rate =
                        u32::from_le_bytes([fmt_data[4], fmt_data[5], fmt_data[6], fmt_data[7]]);
                }
                b"data" => {
                    return Ok((channels, sample_rate));
                }
                _ => {
                    let mut skip = vec![0u8; chunk_size];
                    if chunk_size > 0 {
                        let _ = reader.read_exact(&mut skip);
                    }
                }
            }
        }
    }

    fn pause(&mut self) -> Result<(), String> {
        if self.current_path.is_none() {
            return Err("No hay ninguna canción cargada".to_string());
        }

        if self.is_paused {
            return Ok(());
        }

        self.paused_position = self.current_position_duration();
        self.started_at = None;
        self.is_paused = true;

        // A fade cannot survive a pause: resuming would find the ramp already
        // expired and jump the outgoing track to silence.
        self.cancel_fade();

        if self.stream_url.is_some() {
            // A live stream has to be disconnected, not held. Keeping ffmpeg
            // running against a paused sink just fills the buffer, so resuming
            // would play minutes-old audio and keep drifting further behind.
            self.shutdown_all();
        } else if let Some(playback) = self.current.as_ref() {
            playback.sink.pause();
        }

        Ok(())
    }

    fn resume(&mut self) -> Result<(), String> {
        if self.current_path.is_none() {
            return Err("No hay ninguna canción cargada".to_string());
        }

        if !self.is_paused {
            return Ok(());
        }

        // Reconnect rather than resume: the stream was torn down on pause, and
        // a station is live anyway — the listener wants what is on air now.
        if let Some(url) = self.stream_url.clone() {
            self.shutdown_all();
            let script = Self::stream_concat_script(&url)?;
            let playback =
                self.spawn_playback(&Self::stream_ffmpeg_args(), self.volume, Some(&script))?;
            self.current = Some(playback);
        } else if let Some(playback) = self.current.as_ref() {
            playback.sink.play();
        }

        self.started_at = Some(Instant::now());
        self.is_paused = false;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), String> {
        self.shutdown_all();
        self.next_track = None;
        self.current_path = None;
        self.stream_url = None;
        self.is_remote_stream = false;
        self.current_metadata = None;
        self.current_duration = None;
        self.started_at = None;
        self.paused_position = Duration::from_secs(0);
        self.is_paused = false;
        Ok(())
    }

    fn seek(&mut self, second: u64) -> Result<(), String> {
        if self.stream_url.is_some() {
            return Err("No se puede avanzar ni retroceder en una radio en vivo".to_string());
        }
        if self.is_remote_stream {
            // Una pista remota llega por una tubería de ffmpeg y su `current_path`
            // es la identidad pública, no una ruta ni la URL firmada: no hay de
            // dónde re-pedir desde un offset. Avanzar/retroceder queda pendiente.
            return Err(
                "Todavía no se puede avanzar ni retroceder en una pista remota".to_string(),
            );
        }

        // Streaming: re-spawn ffmpeg from the target offset (fast input seek).
        let path = self
            .current_path
            .clone()
            .ok_or_else(|| "No hay ninguna canción cargada".to_string())?;

        let target = match self.current_duration {
            Some(dur) if dur.as_secs() > 0 => second.min(dur.as_secs()),
            _ => second,
        };
        let was_paused = self.is_paused;

        // Seeking redefines where the track is, so a fade that was triggered by
        // the old position no longer means anything.
        self.shutdown_all();
        let playback =
            self.spawn_playback(&Self::file_ffmpeg_args(&path, target), self.volume, None)?;
        let sink_paused = was_paused;
        if sink_paused {
            playback.sink.pause();
        }
        self.current = Some(playback);
        self.paused_position = Duration::from_secs(target);

        if was_paused {
            self.started_at = None;
            self.is_paused = true;
        } else {
            self.started_at = Some(Instant::now());
            self.is_paused = false;
        }
        Ok(())
    }

    /// Sets the overlap length. Zero turns it off.
    ///
    /// Takes effect on the *next* transition: a fade already running keeps the
    /// length it started with, so the ramp cannot be moved out from under
    /// itself.
    fn set_crossfade(&mut self, seconds: f32) -> Result<(), String> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err("Duración de encadenado inválida".to_string());
        }

        self.crossfade = Duration::from_secs_f32(seconds).min(MAX_CROSSFADE);
        Ok(())
    }

    fn set_volume(&mut self, volume: f32) -> Result<(), String> {
        if !volume.is_finite() {
            return Err("Volumen inválido".to_string());
        }

        let normalized = volume.clamp(0.0, 2.0);
        self.volume = normalized;

        // Mid-fade the ramp owns both sinks, so the new level is applied by
        // scaling it into the curve rather than by overwriting the gains.
        if let Some(fade) = self.fade.as_mut() {
            fade.volume = normalized;
            let (out_gain, in_gain) = equal_power_gains(fade.progress());
            if let Some(playback) = self.outgoing.as_ref() {
                playback.sink.set_volume(normalized * out_gain);
            }
            if let Some(playback) = self.current.as_ref() {
                playback.sink.set_volume(normalized * in_gain);
            }
        } else if let Some(playback) = self.current.as_ref() {
            playback.sink.set_volume(normalized);
        }

        Ok(())
    }

    /// Starts the overlap if the current track is within `CROSSFADE` of its end.
    ///
    /// Returns the metadata of the track that just became current, so the caller
    /// can tell the frontend — the UI, MPRIS and Discord have to change at the
    /// moment the new track becomes audible, not when the old one goes silent.
    ///
    /// Note what this does to the notion of "current": the incoming track takes
    /// over `current_path`, `current_metadata` and the clock immediately. The
    /// outgoing one keeps playing but is no longer what the player considers to
    /// be on. That is what keeps a manual skip during the overlap unambiguous.
    fn maybe_start_fade(&mut self) -> Option<Arc<NowPlayingMetadata>> {
        // Ni radio (`stream_url`) ni pista remota (`is_remote_stream`) arrancan un
        // encadenado: el reloj del cruce es de pared, y sobre una pista remota que
        // depende de la red el final estimado puede no coincidir con el audio real.
        if self.fade.is_some()
            || self.is_paused
            || self.stream_url.is_some()
            || self.is_remote_stream
        {
            return None;
        }
        if self.crossfade.is_zero() {
            self.motivo("el encadenado está en cero");
            return None;
        }
        // Nada sonando, nada de donde salir.
        self.current.as_ref()?;

        // Needs a known duration: without one there is no way to know the end
        // is coming, and the plain end-of-track path handles those files.
        let Some(duration) = self.current_duration else {
            self.motivo("la pista no declara duración");
            return None;
        };
        if duration <= self.crossfade {
            self.motivo("la pista dura menos que el cruce");
            return None;
        }

        let Some(next_path) = self.next_track.clone() else {
            self.motivo("nadie dijo cuál es la próxima pista");
            return None;
        };
        let position = self.current_position_duration();
        if duration.saturating_sub(position) > self.crossfade {
            return None;
        }

        if !next_path.exists() {
            // A queued file that has since been moved or deleted. Dropping the
            // hint lets the track end normally instead of retrying every tick.
            self.next_track = None;
            return None;
        }

        let metadata = extract_now_playing_metadata_with_cover_cache(
            &next_path,
            &mut self.cover_cache_by_path,
            &mut self.dominant_color_cache_by_path,
            &mut self.tapa_por_carpeta,
        )
        .ok()
        .map(Arc::new);
        self.trim_caches();

        // The incoming track starts silent and is raised by the ramp; starting
        // at full volume is the "spike" the acceptance criteria rule out.
        let playback = match self.spawn_playback(&Self::file_ffmpeg_args(&next_path, 0), 0.0, None)
        {
            Ok(playback) => playback,
            Err(_) => {
                // ffmpeg refused this file. Let the current track finish and
                // let the normal end-of-track path deal with it.
                self.next_track = None;
                return None;
            }
        };

        let total = metadata.as_ref().map(|m| m.duration_seconds).unwrap_or(0);

        self.outgoing = self.current.take();
        self.current = Some(playback);
        self.fade = Some(Fade {
            started_at: Instant::now(),
            volume: self.volume,
            duration: self.crossfade,
        });

        // La traza va **acá**, cuando el cruce ya arrancó de verdad.
        //
        // Antes se emitía antes de comprobar que el archivo existiera y antes de
        // que `spawn_playback` devolviera bien, así que en los dos caminos de
        // error el registro afirmaba que el cruce había empezado cuando la
        // función devolvía `None`.
        self.ultimo_motivo = None;
        traza(&format!(
            "cruce iniciado: reloj={}s de {}s, siguiente={}",
            position.as_secs(),
            duration.as_secs(),
            next_path.display()
        ));

        self.current_path = Some(next_path);
        self.current_metadata = metadata.clone();
        self.current_duration = Some(Duration::from_secs(total));
        self.started_at = Some(Instant::now());
        self.paused_position = Duration::from_secs(0);
        self.next_track = None;

        metadata
    }

    /// Anota por qué no se cruzó, **sólo si cambió** respecto de la vuelta
    /// anterior.
    fn motivo(&mut self, cual: &'static str) {
        if self.ultimo_motivo == Some(cual) {
            return;
        }
        self.ultimo_motivo = Some(cual);
        traza(&format!("no se cruza: {cual}"));
    }

    /// Steps the volume ramp, and finishes the fade once the overlap is over.
    fn tick_fade(&mut self) {
        let Some(fade) = self.fade.as_ref() else {
            return;
        };

        let progress = fade.progress();
        let volume = fade.volume;
        let (out_gain, in_gain) = equal_power_gains(progress);

        if let Some(playback) = self.current.as_ref() {
            playback.sink.set_volume(volume * in_gain);
        }

        if progress >= 1.0 {
            if let Some(playback) = self.outgoing.take() {
                playback.shutdown();
            }
            self.fade = None;
            if let Some(playback) = self.current.as_ref() {
                playback.sink.set_volume(volume);
            }
            return;
        }

        if let Some(playback) = self.outgoing.as_mut() {
            playback.sink.set_volume(volume * out_gain);
            // A track shorter than the overlap runs out before the ramp ends.
            // Releasing it early frees the process; the ramp carries on for the
            // incoming side.
            if playback.drained() {
                if let Some(playback) = self.outgoing.take() {
                    playback.shutdown();
                }
            }
        }
    }

    fn is_fading(&self) -> bool {
        self.fade.is_some()
    }

    /// Whether the loaded track has played to its end.
    ///
    /// ffmpeg having exited *and* the sink having drained means every decoded
    /// sample has been heard. Checking the sink alone would fire at the moment
    /// playback starts, before the first buffer arrives.
    ///
    /// The frontend used to infer this from the position reaching the duration,
    /// which never happened for a file whose tags carry no duration — those
    /// tracks ended and the player simply sat there instead of moving on.
    fn track_finished(&mut self) -> bool {
        if self.current_path.is_none() || self.is_paused || self.stream_url.is_some() {
            return false;
        }

        // Never during a fade: the incoming track has barely started and the
        // outgoing one is deliberately being drained.
        if self.fade.is_some() {
            return false;
        }

        match self.current.as_mut() {
            Some(playback) => playback.drained(),
            None => false,
        }
    }

    /// Si la pista que acaba de terminar se cortó por red en vez de llegar al
    /// final. Sólo tiene sentido llamarla cuando [`Self::track_finished`] dio
    /// `true`, y antes de `stop` (que borra la duración y la bandera). Ver
    /// [`es_corte_remoto`].
    ///
    /// La posición es el audio reproducido de verdad
    /// ([`Playback::played_duration`]), no el reloj de pared: así un tramo de
    /// red lenta antes del corte no infla la posición hasta hacer pasar por
    /// «terminada» una pista a la que le faltaba audio.
    fn fue_corte_remoto(&self) -> bool {
        let position = self
            .current
            .as_ref()
            .map(Playback::played_duration)
            .unwrap_or_default();
        es_corte_remoto(self.is_remote_stream, position, self.current_duration)
    }

    fn current_position_duration(&self) -> Duration {
        let mut position = self.paused_position;

        if !self.is_paused {
            if let Some(started_at) = self.started_at {
                position += started_at.elapsed();
            }
        }

        if let Some(duration) = self.current_duration {
            position = position.min(duration);
        }

        position
    }

    fn progress_snapshot(&self) -> PlaybackProgressEvent {
        let position = self.current_position_duration();
        let duration_seconds = self.current_duration.map(|duration| duration.as_secs());
        let is_playing = self.current_path.is_some()
            && !self.is_paused
            && self.current.as_ref().is_some_and(|p| !p.sink.empty());

        PlaybackProgressEvent {
            path: self
                .current_path
                .as_ref()
                .map(|path| path.to_string_lossy().to_string()),
            position_seconds: position.as_secs(),
            duration_seconds,
            is_playing,
            is_paused: self.is_paused,
            volume: self.volume,
            now_playing: self.current_metadata.clone(),
        }
    }
}

fn run_audio_loop(
    app_handle: AppHandle,
    command_rx: Receiver<AudioCommand>,
    playback_snapshot: Arc<Mutex<PlaybackProgressEvent>>,
) {
    let mut manager = match AudioManager::new() {
        Ok(manager) => manager,
        Err(error) => loop {
            match command_rx.recv() {
                Ok(AudioCommand::PlayFile { respond_to, .. })
                | Ok(AudioCommand::PlayStream { respond_to, .. })
                | Ok(AudioCommand::PlayRemote { respond_to, .. })
                | Ok(AudioCommand::Pause { respond_to })
                | Ok(AudioCommand::Stop { respond_to })
                | Ok(AudioCommand::Resume { respond_to })
                | Ok(AudioCommand::Seek { respond_to, .. })
                | Ok(AudioCommand::SetVolume { respond_to, .. })
                | Ok(AudioCommand::SetNextTrack { respond_to, .. })
                | Ok(AudioCommand::SetCrossfade { respond_to, .. }) => {
                    let _ = respond_to.send(Err(error.clone()));
                }
                Ok(AudioCommand::Shutdown) => return,
                Err(_) => return,
            }
        },
    };

    // No separate Tokio runtime needed for blocking stream playback.

    // Which track's metadata the frontend already has.
    let mut last_published_track: Option<String> = None;

    let mut tick = IDLE_TICK;

    loop {
        match command_rx.recv_timeout(tick) {
            Ok(AudioCommand::PlayFile {
                file_path,
                seek_to,
                respond_to,
            }) => {
                let _ = respond_to.send(manager.play_file(file_path, seek_to));
                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Ok(AudioCommand::PlayStream {
                url,
                station_name,
                respond_to,
            }) => {
                // Use blocking playback on the audio thread to stream without downloading entire data.
                let result = manager.play_stream_blocking(&url, &station_name);
                let _ = respond_to.send(result);
                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Ok(AudioCommand::PlayRemote { track, respond_to }) => {
                let result = manager.play_remote_blocking(&track);
                let _ = respond_to.send(result);
                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Ok(AudioCommand::Pause { respond_to }) => {
                let _ = respond_to.send(manager.pause());
                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Ok(AudioCommand::Stop { respond_to }) => {
                let _ = respond_to.send(manager.stop());
                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Ok(AudioCommand::Resume { respond_to }) => {
                let _ = respond_to.send(manager.resume());
                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Ok(AudioCommand::Seek { second, respond_to }) => {
                let _ = respond_to.send(manager.seek(second));
                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Ok(AudioCommand::SetCrossfade {
                seconds,
                respond_to,
            }) => {
                let _ = respond_to.send(manager.set_crossfade(seconds));
                // No snapshot: the setting changes nothing about what is
                // playing right now.
            }
            Ok(AudioCommand::SetNextTrack {
                file_path,
                respond_to,
            }) => {
                traza(&format!("SetNextTrack: {file_path:?}"));
                manager.next_track = file_path.map(PathBuf::from);
                let _ = respond_to.send(Ok(()));
                // No snapshot: a hint about what comes next changes nothing the
                // frontend is showing, and this arrives on every queue edit.
            }
            Ok(AudioCommand::SetVolume { volume, respond_to }) => {
                let _ = respond_to.send(manager.set_volume(volume));
                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Ok(AudioCommand::Shutdown) => {
                let _ = manager.stop();
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                // The overlap is driven from here rather than from its own
                // thread: everything that can cancel it — pause, seek, skip,
                // stop — is already serialised through this loop, so a separate
                // thread would need to take a lock on all of it to do the same
                // work.
                manager.tick_fade();

                if let Some(metadata) = manager.maybe_start_fade() {
                    // Emitted at the *start* of the overlap, which is the point
                    // the new track becomes audible. The frontend advances its
                    // queue off this instead of waiting for the old track to
                    // finish, so the cover, the title, MPRIS and Discord change
                    // together with what is being heard.
                    let _ = app_handle.emit("audio-crossfade-started", metadata.as_ref());
                }

                // Announce the end of a track before publishing, so the
                // frontend gets the finished path rather than an already
                // cleared state.
                if manager.track_finished() {
                    let finished = manager
                        .current_path
                        .as_ref()
                        .map(|path| path.to_string_lossy().to_string());
                    // Se mira antes de `stop`, que borra la duración y la
                    // bandera de remota de las que depende la decisión.
                    let corte = manager.fue_corte_remoto();
                    let _ = manager.stop();
                    if corte {
                        // Una pista remota que se cortó a mitad: se avisa en vez
                        // de pasar como si hubiera terminado, para que la ventana
                        // no avance la cola como en un fin normal.
                        let _ = app_handle.emit("audio-track-interrupted", finished);
                    } else {
                        let _ = app_handle.emit("audio-track-finished", finished);
                    }
                }

                publish_snapshot(
                    &app_handle,
                    &playback_snapshot,
                    &mut last_published_track,
                    manager.progress_snapshot(),
                );
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // Idle costs two wakeups a second; a fade needs forty. Switching only
        // while one runs keeps the ramp smooth without turning the whole
        // service into a busy loop — the cost this project keeps removing from
        // other daemons.
        tick = if manager.is_fading() {
            FADE_TICK
        } else {
            IDLE_TICK
        };
    }
}

/// Identifies the track a snapshot is describing, for deciding whether the
/// heavy metadata has to travel again.
fn now_playing_identity(snapshot: &PlaybackProgressEvent) -> Option<String> {
    snapshot
        .now_playing
        .as_ref()
        .map(|metadata| metadata.path.clone())
}

fn publish_snapshot(
    app_handle: &AppHandle,
    playback_snapshot: &Arc<Mutex<PlaybackProgressEvent>>,
    last_published_track: &mut Option<String>,
    snapshot: PlaybackProgressEvent,
) {
    // The shared snapshot always keeps the full metadata: it is what
    // `get_playback_state` and the MPRIS bridge read.
    if let Ok(mut shared_snapshot) = playback_snapshot.lock() {
        *shared_snapshot = snapshot.clone();
    }

    // El registro de lo escuchado se lleva acá y no en la ventana: esto es por
    // dónde pasa la reproducción de verdad, y así lo que se anota no depende de
    // qué vista esté abierta. Casi todos los tics son dos comparaciones.
    let novedades = crate::historial::anotar_si_corresponde(&snapshot);

    // Y lo mismo afuera, si alguien lo configuró. Va después y con lo que el
    // historial ya decidió: la regla de cuándo cuenta una escucha es una sola,
    // y resulta que la local y la de Last.fm son la misma.
    crate::lastfm::contar(&novedades, &snapshot);

    // Strip the metadata from the twice-a-second tick unless the track changed.
    //
    // `now_playing` carries the album art as a base64 data URL — routinely
    // hundreds of kilobytes. Sending it on every tick meant serialising and
    // pushing the cover across the IPC bridge twice per second for as long as
    // music played, which the receiving side then re-parsed and wrote to disk.
    // The cover only ever changes when the track does.
    let mut event = snapshot;
    let identity = now_playing_identity(&event);
    if identity.is_some() && identity == *last_published_track {
        event.now_playing = None;
    } else {
        *last_published_track = identity;
    }

    let _ = app_handle.emit("audio-playback-progress", event);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the issue asked for: ffmpeg's `c1=tri`, a straight line.
    ///
    /// Only defined here, in the tests, because it is the thing being rejected —
    /// the comparison below is the reason the real curve is not this.
    fn linear_gains(t: f32) -> (f32, f32) {
        let t = t.clamp(0.0, 1.0);
        (1.0 - t, t)
    }

    #[test]
    fn el_stream_de_ffmpeg_lee_la_entrada_por_la_tuberia() {
        // La entrada de un stream es el demuxer `concat` leído de stdin
        // (`pipe:0`); la URL firmada ya no va en el argv, sino en el script que
        // se escribe por la tubería. Ver `stream_concat_script`.
        let args = AudioManager::stream_ffmpeg_args();
        let entrada = args.iter().position(|a| a == "-i").expect("falta -i");
        assert_eq!(args[entrada + 1], "pipe:0");
        let concat = args
            .iter()
            .position(|a| a == "concat")
            .expect("falta concat");
        assert!(concat < entrada, "`-f concat` tiene que ir antes de `-i`");
    }

    #[test]
    fn el_script_de_concat_mantiene_el_rw_timeout() {
        // El tope de red (que antes iba en el argv como `-rw_timeout`) ahora
        // viaja como directiva `option` de la entrada, porque a través de
        // `concat` las opciones del argv no llegan a la conexión http anidada.
        let script = AudioManager::stream_concat_script("http://nas/stream").expect("URL válida");
        assert!(
            script.contains("option rw_timeout 15000000"),
            "el script tiene que conservar el rw_timeout: {script}"
        );
    }

    const URL_FIRMADA: &str = "http://nas/rest/stream?id=7&u=joaco&t=9f8a7b6c5d4e&s=aB3xZ";

    /// Reproduce el armado viejo (antes del fix de #106): la URL firmada iba
    /// como valor de `-i` en el argv. Sólo existe acá, como contraste: es lo
    /// que la prueba de abajo rechaza.
    fn stream_ffmpeg_args_viejo(url: &str) -> Vec<String> {
        [
            "-v",
            "quiet",
            "-i",
            url,
            "-f",
            "wav",
            "-acodec",
            "pcm_f32le",
            "pipe:1",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect()
    }

    #[test]
    fn el_argv_de_ffmpeg_no_filtra_la_url_firmada_ni_sus_credenciales() {
        // Regresión de #106: cualquier proceso local lee el argv por
        // `/proc/<pid>/cmdline`. Con el armado viejo la URL (con `u`, `t` y
        // `s` de Subsonic) iba en `-i`, y esta prueba fallaba; ahora el argv no
        // lleva nada de la URL.
        let viejo = stream_ffmpeg_args_viejo(URL_FIRMADA);
        assert!(
            viejo.iter().any(|a| a.contains("t=9f8a7b6c5d4e")),
            "contraste: el armado viejo sí filtraba el token"
        );

        let args = AudioManager::stream_ffmpeg_args();
        for secreto in [URL_FIRMADA, "9f8a7b6c5d4e", "aB3xZ", "joaco", "http://nas"] {
            assert!(
                !args.iter().any(|a| a.contains(secreto)),
                "el argv no puede llevar `{secreto}`: {args:?}"
            );
        }
        assert!(
            !args
                .iter()
                .any(|a| a.contains("://") && !a.starts_with("pipe")),
            "ningún argumento debe ser una URL: {args:?}"
        );
    }

    #[test]
    fn el_script_de_concat_lleva_la_url_exacta_por_stdin() {
        let script = AudioManager::stream_concat_script(URL_FIRMADA).expect("URL válida");
        assert!(
            script.contains(&format!("file '{URL_FIRMADA}'\n")),
            "la URL tiene que ir completa dentro de `file '...'`: {script}"
        );
        assert!(script.starts_with("ffconcat version 1.0\n"));
        assert!(script.contains("option rw_timeout 15000000"));
    }

    /// Armado viejo del script (antes de rechazar caracteres de control): sólo
    /// escapaba la comilla. Existe acá como contraste de la inyección.
    fn stream_concat_script_sin_chequeo(url: &str) -> String {
        let escaped = url.replace('\'', "'\\''");
        format!("ffconcat version 1.0\nfile '{escaped}'\noption rw_timeout 15000000\n")
    }

    #[test]
    fn una_url_con_salto_de_linea_se_rechaza_y_no_inyecta_directivas() {
        // Contraste: sin el chequeo, un `\n` abre una línea `file` extra.
        let atacante = "http://h/x\nfile 'otra'";
        let viejo = stream_concat_script_sin_chequeo(atacante);
        assert!(
            viejo.lines().filter(|l| l.starts_with("file ")).count() > 1,
            "contraste: el armado viejo inyectaba una segunda línea file: {viejo}"
        );

        for url in [atacante, "http://h/x\rfile 'otra'", "http://h/x\0y"] {
            assert!(
                AudioManager::stream_concat_script(url).is_err(),
                "tiene que rechazar la URL con caracteres de control: {url:?}"
            );
        }
        assert!(AudioManager::stream_concat_script("http://h/x?a=b&c=d").is_ok());
    }

    /// Escritor que siempre falla, para el camino de error de la tubería.
    struct EscritorRoto;

    impl std::io::Write for EscritorRoto {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "tubería cerrada",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn el_payload_se_escribe_completo_por_la_tuberia_de_stdin() {
        let payload =
            AudioManager::stream_concat_script("http://nas/rest/stream?id=7").expect("URL válida");
        let mut destino: Vec<u8> = Vec::new();
        assert_eq!(
            AudioManager::write_stdin_payload(&mut destino, &payload),
            Ok(())
        );
        assert_eq!(destino, payload.as_bytes());
    }

    #[test]
    fn un_fallo_al_escribir_el_payload_se_informa_como_error() {
        let err = AudioManager::write_stdin_payload(EscritorRoto, "ffconcat version 1.0\n")
            .expect_err("tiene que fallar");
        assert!(
            err.contains("Error al enviar la entrada a ffmpeg"),
            "mensaje inesperado: {err}"
        );
        assert!(err.contains("tubería cerrada"), "falta la causa: {err}");
    }

    #[test]
    fn una_comilla_en_la_url_se_escapa_y_no_inyecta_lineas() {
        let script = AudioManager::stream_concat_script("http://nas/rest/stream?u=o'brien")
            .expect("URL válida");
        assert!(
            script.contains(r"file 'http://nas/rest/stream?u=o'\''brien'"),
            "la comilla tiene que escaparse como '\\'': {script}"
        );
        let lineas: Vec<&str> = script.lines().collect();
        assert_eq!(lineas.len(), 3, "sólo tres líneas: {lineas:?}");
        assert_eq!(
            lineas
                .iter()
                .filter(|l| l.starts_with("ffconcat version 1.0"))
                .count(),
            1
        );
        assert_eq!(lineas.iter().filter(|l| l.starts_with("file ")).count(), 1);
        assert_eq!(
            lineas.iter().filter(|l| l.starts_with("option ")).count(),
            1
        );
    }

    #[test]
    fn the_fade_starts_on_the_old_track_and_ends_on_the_new_one() {
        let (out, incoming) = equal_power_gains(0.0);
        assert!((out - 1.0).abs() < 1e-6);
        assert!(incoming.abs() < 1e-6);

        let (out, incoming) = equal_power_gains(1.0);
        assert!(out.abs() < 1e-6);
        assert!((incoming - 1.0).abs() < 1e-6);
    }

    #[test]
    fn the_summed_power_never_moves() {
        // This is the acceptance criterion "no volume drops or spikes", stated
        // as arithmetic: two uncorrelated signals add as the sum of squares.
        for step in 0..=100 {
            let t = step as f32 / 100.0;
            let (out, incoming) = equal_power_gains(t);
            let power = out * out + incoming * incoming;
            assert!(
                (power - 1.0).abs() < 1e-5,
                "en t={t} la potencia dio {power}"
            );
        }
    }

    #[test]
    fn a_linear_fade_would_have_dipped_in_the_middle() {
        // Halfway through a linear crossfade both gains are 0.5, so the summed
        // power is 0.5 — about 3 dB down, heard as a slump. Kept as a test so
        // nobody "simplifies" the curve back to a straight line.
        let (out, incoming) = linear_gains(0.5);
        let linear_power = out * out + incoming * incoming;
        assert!((linear_power - 0.5).abs() < 1e-6);

        let (out, incoming) = equal_power_gains(0.5);
        let equal_power = out * out + incoming * incoming;
        assert!((equal_power - 1.0).abs() < 1e-5);
        assert!(equal_power > linear_power);
    }

    #[test]
    fn the_two_sides_cross_exactly_halfway() {
        let (out, incoming) = equal_power_gains(0.5);
        assert!((out - incoming).abs() < 1e-6);
    }

    #[test]
    fn the_gains_are_monotonic() {
        // A ramp that backtracks is audible as a wobble.
        let mut previous = equal_power_gains(0.0);
        for step in 1..=100 {
            let current = equal_power_gains(step as f32 / 100.0);
            assert!(current.0 <= previous.0, "la salida subió en t={step}");
            assert!(current.1 >= previous.1, "la entrada bajó en t={step}");
            previous = current;
        }
    }

    #[test]
    fn out_of_range_progress_is_clamped_rather_than_wrapped() {
        // `progress()` clamps, but a NaN or a negative elapsed time from a clock
        // adjustment would otherwise produce gains outside 0..=1 and a sink
        // volume that rodio would happily apply.
        assert_eq!(equal_power_gains(-1.0), equal_power_gains(0.0));
        assert_eq!(equal_power_gains(2.0), equal_power_gains(1.0));
    }

    #[test]
    fn the_fade_reports_its_progress_from_zero() {
        let fade = Fade {
            started_at: Instant::now(),
            volume: 1.0,
            duration: DEFAULT_CROSSFADE,
        };
        assert!(fade.progress() < 0.01);
    }

    #[test]
    fn the_overlap_is_shorter_than_a_track_worth_crossfading() {
        // `maybe_start_fade` refuses tracks no longer than the overlap: fading a
        // three-second track would mean it is never heard on its own.
        assert!(DEFAULT_CROSSFADE < Duration::from_secs(10));
        assert!(
            FADE_TICK < DEFAULT_CROSSFADE / 50,
            "el ramp se oiría escalonado"
        );
        assert!(DEFAULT_CROSSFADE <= MAX_CROSSFADE);
    }

    #[test]
    fn a_zero_length_fade_reports_itself_finished() {
        // Guards the division in `progress()`: a fade configured to zero must
        // not produce infinity and a volume rodio would happily apply.
        let fade = Fade {
            started_at: Instant::now(),
            volume: 1.0,
            duration: Duration::ZERO,
        };
        assert_eq!(fade.progress(), 1.0);
    }

    #[test]
    fn the_configured_length_is_what_the_ramp_uses() {
        // A fade keeps the length it started with, so changing the setting
        // mid-transition cannot move the finish line.
        let fade = Fade {
            started_at: Instant::now(),
            volume: 1.0,
            duration: Duration::from_secs(8),
        };
        // Barely started: an 8-second ramp is half the progress of a 4-second
        // one at the same instant, and both round to nearly zero here.
        assert!(fade.progress() < 0.01);
    }

    // --- Cosecha del ffmpeg de arranque (issue #112) -----------------------

    /// Estado del proceso según `/proc/<pid>/stat` (tercer campo): `Z` es
    /// zombi. `None` si el proceso ya no existe, es decir, fue cosechado.
    fn process_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // El nombre va entre paréntesis y puede tener espacios: el estado
        // es lo que sigue al último `)`.
        let after_name = stat.rsplit_once(')')?.1;
        after_name.trim_start().chars().next()
    }

    fn spawn_sleeper() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep debería poder lanzarse")
    }

    /// Lanza un proceso que termina enseguida y espera a que quede zombi
    /// (terminó, nadie lo cosechó) sin llamar a `wait`.
    fn spawn_exited_unreaped() -> std::process::Child {
        let child = std::process::Command::new("true")
            .spawn()
            .expect("true debería poder lanzarse");
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_state(pid) != Some('Z') {
            assert!(Instant::now() < deadline, "el proceso nunca llegó a zombi");
            std::thread::yield_now();
        }
        child
    }

    #[test]
    fn soltar_el_guard_sin_into_inner_mata_y_cosecha_el_proceso() {
        // Es el camino de error de `spawn_playback`: un `?` corta el arranque
        // y el guard se suelta sin haber entregado el Child.
        let child = spawn_sleeper();
        let pid = child.id();
        let guard = ReapGuard::new(child);
        assert!(matches!(process_state(pid), Some(c) if c != 'Z'));

        drop(guard);

        assert_eq!(
            process_state(pid),
            None,
            "el proceso debió morir y cosecharse"
        );
    }

    #[test]
    fn soltar_el_guard_cosecha_un_proceso_que_ya_termino_sin_dejar_zombi() {
        // ffmpeg que muere solo durante el arranque (cabecera inválida, entrada
        // rota): queda zombi hasta que alguien lo cosecha.
        let child = spawn_exited_unreaped();
        let pid = child.id();
        assert_eq!(process_state(pid), Some('Z'));

        drop(ReapGuard::new(child));

        assert_eq!(process_state(pid), None, "el zombi debió cosecharse");
    }

    #[test]
    fn into_inner_entrega_el_proceso_vivo_y_el_drop_no_lo_cosecha() {
        let child = spawn_sleeper();
        let pid = child.id();
        let guard = ReapGuard::new(child);

        let mut child = guard.into_inner();

        // El guard ya se soltó dentro de `into_inner`: el proceso sigue vivo.
        assert!(matches!(process_state(pid), Some(c) if c != 'Z'));
        assert_eq!(child.id(), pid);
        assert!(child.try_wait().expect("try_wait").is_none());

        reap_child(&mut child);
        assert_eq!(process_state(pid), None);
    }

    #[test]
    fn el_guard_se_usa_como_el_child_por_deref_y_deref_mut() {
        let child = spawn_sleeper();
        let pid = child.id();
        let mut guard = ReapGuard::new(child);

        // `Deref`: lectura del Child.
        assert_eq!(guard.id(), pid);
        // `DerefMut`: operación que pide `&mut Child`.
        assert!(guard.try_wait().expect("try_wait").is_none());
    }

    #[test]
    fn reap_child_mata_y_cosecha_un_proceso_vivo() {
        let mut child = spawn_sleeper();
        let pid = child.id();

        reap_child(&mut child);

        assert_eq!(process_state(pid), None);
        // Ya cosechado: un segundo `wait` devuelve el estado guardado.
        assert!(child.try_wait().expect("try_wait").is_some());
    }

    #[test]
    fn reap_child_es_inofensivo_con_un_proceso_ya_cosechado() {
        let mut child = spawn_sleeper();
        reap_child(&mut child);
        // Repetirlo no entra en pánico aunque `kill` falle.
        reap_child(&mut child);
    }

    #[test]
    fn la_pista_remota_reconecta_tras_una_pausa_larga() {
        let script =
            AudioManager::remote_concat_script("http://nas/rest/stream?id=7").expect("URL válida");

        assert!(script.contains("option reconnect 1\n"));
        assert!(script.contains("option reconnect_delay_max 2\n"));
        // Sin `reconnect_streamed`: con un servidor sin `Range` reconectaría
        // desde el byte 0 y la pista se repetiría en vez de avisarse el corte.
        assert!(!script.contains("reconnect_streamed"));
        // Conserva lo de siempre: la URL y el tiempo de espera de lectura.
        assert!(script.contains("file 'http://nas/rest/stream?id=7'"));
        assert!(script.contains("option rw_timeout 15000000"));
    }

    #[test]
    fn las_muestras_reproducidas_se_convierten_en_segundos() {
        // Estéreo a 44100 Hz: un segundo son 88200 muestras intercaladas.
        assert_eq!(played_seconds(88_200, 2, 44_100), Duration::from_secs(1));
        assert_eq!(played_seconds(8_000, 2, 8_000), Duration::from_millis(500));
        assert_eq!(played_seconds(0, 2, 44_100), Duration::ZERO);
    }

    #[test]
    fn sin_geometria_de_audio_no_se_mide_nada() {
        assert_eq!(played_seconds(1_000, 0, 44_100), Duration::ZERO);
        assert_eq!(played_seconds(1_000, 2, 0), Duration::ZERO);
    }

    #[test]
    fn la_fuente_cuenta_las_muestras_que_rodio_consumio() {
        let (tx, rx) = mpsc::channel::<Vec<f32>>();
        let played = Arc::new(AtomicU64::new(0));
        let mut source = StreamSource {
            rx,
            current: Vec::new(),
            pos: 0,
            channels: 2,
            sample_rate: 44_100,
            played_samples: played.clone(),
        };
        tx.send(vec![0.1; 10]).unwrap();
        tx.send(vec![0.2; 7]).unwrap();
        tx.send(vec![0.3; 5]).unwrap();
        drop(tx);

        let mut entregadas = 0;
        while source.next().is_some() {
            entregadas += 1;
        }

        assert_eq!(entregadas, 22);
        assert_eq!(played.load(Ordering::Relaxed), 22);
    }

    #[test]
    fn la_radio_no_reconecta() {
        // Una radio en vivo no se retoma desde un offset: reconectar la dejaría
        // reintentando en vez de avisar el corte.
        let script = AudioManager::stream_concat_script("http://radio/live").expect("URL válida");

        assert!(!script.contains("reconnect"));
        assert!(script.contains("option rw_timeout 15000000"));
    }

    #[test]
    fn la_pista_remota_rechaza_los_caracteres_de_control_como_la_radio() {
        for url in [
            "http://h/x\nfile 'file:///etc/passwd'",
            "http://h/x\roption x 1",
        ] {
            assert!(
                AudioManager::remote_concat_script(url).is_err(),
                "tenía que rechazar {url:?}"
            );
        }
    }

    #[test]
    fn una_remota_cortada_a_mitad_es_un_corte() {
        let dur = Some(Duration::from_secs(180));
        assert!(es_corte_remoto(true, Duration::from_secs(60), dur));
    }

    #[test]
    fn una_remota_que_llego_al_final_no_es_un_corte() {
        let dur = Some(Duration::from_secs(180));
        assert!(!es_corte_remoto(true, Duration::from_secs(178), dur));
        assert!(!es_corte_remoto(true, Duration::from_secs(180), dur));
    }

    #[test]
    fn una_pista_local_nunca_es_un_corte_remoto() {
        let dur = Some(Duration::from_secs(180));
        assert!(!es_corte_remoto(false, Duration::from_secs(60), dur));
    }

    #[test]
    fn sin_duracion_conocida_no_es_un_corte() {
        // Una radio no tiene final: no se puede saber si se cortó antes de él.
        assert!(!es_corte_remoto(true, Duration::from_secs(60), None));
    }

    #[test]
    fn una_pista_muy_corta_no_es_un_corte() {
        for segundos in [0, 3, 5] {
            let dur = Some(Duration::from_secs(segundos));
            assert!(!es_corte_remoto(true, Duration::ZERO, dur));
        }
    }

    #[test]
    fn el_borde_de_la_tolerancia_cuenta_como_final() {
        let dur = Some(Duration::from_secs(180));
        // position + 5 s == duración: dentro de la tolerancia.
        assert!(!es_corte_remoto(true, Duration::from_secs(175), dur));
        // Un segundo más lejos del final: ya es un corte.
        assert!(es_corte_remoto(true, Duration::from_secs(174), dur));
    }
}
