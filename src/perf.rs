//! Performance quand MyStream n'est pas au premier plan (en jeu) : Windows
//! bride les programmes en arrière-plan (minuteur à 15,6 ms, « économie
//! d'énergie » qui ralentit le processeur). Comme OBS, MyStream demande à ne
//! pas être bridé et garde un minuteur à 1 ms. La priorité (processeur et carte
//! graphique) est choisie par l'utilisateur (Paramètres > Général) et vaut aussi
//! pour les FFmpeg que MyStream lance.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// 0 = normale, 1 = supérieure à la normale, 2 = haute.
static LEVEL: AtomicU8 = AtomicU8::new(1);
static GPU: AtomicBool = AtomicBool::new(false);

pub const LEVELS: [(&str, &str); 3] = [
    ("normal", "Normale (le jeu passe en premier)"),
    ("above", "Supérieure à la normale (recommandé, comme OBS)"),
    ("high", "Haute (si le live saccade ; le reste peut ralentir)"),
];

/// À appeler une fois au démarrage.
pub fn boost_process() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Media::timeBeginPeriod;
        use windows::Win32::System::Threading::GetCurrentProcess;
        timeBeginPeriod(1);
        no_throttling(GetCurrentProcess());
        log::info!("Performance : minuteur 1 ms, pas de bridage en arrière-plan");
    }
}

/// Applique le niveau choisi (« normal », « above », « high ») et la priorité sur la carte graphique.
pub fn apply(level: &str, gpu: bool) {
    let n = match level {
        "normal" => 0,
        "high" => 2,
        _ => 1,
    };
    LEVEL.store(n, Ordering::Relaxed);
    GPU.store(gpu, Ordering::Relaxed);
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, HIGH_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, SetPriorityClass};
        let class = [NORMAL_PRIORITY_CLASS, ABOVE_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS][n as usize];
        let me = GetCurrentProcess();
        match SetPriorityClass(me, class) {
            Ok(()) => log::info!("Priorité de MyStream : {}", LEVELS[n as usize].1),
            Err(e) => log::warn!("Priorité refusée : {e}"),
        }
        gpu_priority(me, "MyStream", gpu);
    }
}

/// Classe de priorité des FFmpeg lancés par MyStream (indicateur de création Windows) :
/// la même que MyStream, sans dépasser « supérieure à la normale ».
#[cfg_attr(not(windows), allow(dead_code))]
pub fn child_flags() -> u32 {
    match LEVEL.load(Ordering::Relaxed) {
        0 => 0x0000_0020, // NORMAL_PRIORITY_CLASS
        _ => 0x0000_8000, // ABOVE_NORMAL_PRIORITY_CLASS
    }
}

/// Priorité sur la carte graphique (comme OBS lancé en administrateur) : quand un jeu
/// sature la carte, la composition et l'encodage du live passent quand même à temps,
/// au prix d'un peu de fluidité pour le jeu. Windows ne l'accorde qu'en administrateur.
#[cfg(windows)]
unsafe fn gpu_priority(process: windows::Win32::Foundation::HANDLE, name: &str, high: bool) {
    use windows::Wdk::Graphics::Direct3D::{
        D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL, D3DKMTSetProcessSchedulingPriorityClass,
    };
    let class = if high { D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH } else { D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL };
    let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(process, class) };
    match (high, status.is_ok()) {
        (true, true) => log::info!("{name} : priorité haute sur la carte graphique"),
        (true, false) => log::info!("{name} : priorité sur la carte graphique non accordée (lancez MyStream en administrateur)"),
        _ => {}
    }
}

#[cfg(windows)]
unsafe fn no_throttling(process: windows::Win32::Foundation::HANDLE) {
    use windows::Win32::System::Threading::{
        PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    // Masque de contrôle activé et état à 0 : bridage explicitement désactivé.
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    let r = unsafe {
        SetProcessInformation(
            process,
            ProcessPowerThrottling,
            &state as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if let Err(e) = r {
        log::warn!("Désactivation du bridage refusée : {e}");
    }
}

/// FFmpeg lancé par MyStream : pas de bridage non plus.
pub fn boost_child(_child: &std::process::Child) {
    #[cfg(windows)]
    unsafe {
        use std::os::windows::io::AsRawHandle;
        let h = windows::Win32::Foundation::HANDLE(_child.as_raw_handle());
        no_throttling(h);
        gpu_priority(h, "FFmpeg", GPU.load(Ordering::Relaxed));
    }
}

/// Fil du rendu : priorité la plus haute, et inscrit au planificateur multimédia de
/// Windows (MMCSS, tâche « Capture ») pour garder la cadence quand le jeu prend tout.
pub fn boost_thread() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    media_thread(Media::Capture);
}

/// Tâches du planificateur multimédia de Windows (MMCSS), comme les logiciels audio et vidéo.
#[derive(Clone, Copy, Debug)]
pub enum Media {
    /// Mixage du son : la catégorie la plus haute (prévue pour l'audio professionnel).
    ProAudio,
    /// Rendu, capture, envoi des images à l'encodeur.
    Capture,
    /// Envoi du live vers les plateformes.
    Distribution,
}

/// Inscrit le fil courant au planificateur multimédia de Windows : Windows lui garde
/// du temps processeur et une priorité « échéance média » (pas de bridage), même quand
/// le jeu sature le processeur, tout en laissant une part réservée aux autres
/// programmes. Rien en priorité « normale » (le jeu passe en premier). Sans droits
/// administrateur ; l'inscription s'arrête avec le fil.
pub fn media_thread(task: Media) {
    if LEVEL.load(Ordering::Relaxed) == 0 {
        return;
    }
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{AVRT_PRIORITY_HIGH, AVRT_PRIORITY_NORMAL, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority};
        use windows::core::w;
        let name = match task {
            Media::ProAudio => w!("Pro Audio"),
            Media::Capture => w!("Capture"),
            Media::Distribution => w!("Distribution"),
        };
        let mut index = 0u32;
        match AvSetMmThreadCharacteristicsW(name, &mut index) {
            Ok(h) => {
                // Priorité haute dans la tâche seulement au niveau « Haute ».
                let p = if LEVEL.load(Ordering::Relaxed) >= 2 { AVRT_PRIORITY_HIGH } else { AVRT_PRIORITY_NORMAL };
                let _ = AvSetMmThreadPriority(h, p);
            }
            Err(e) => log::info!("Planificateur multimédia ({task:?}) refusé : {e}"),
        }
    }
    #[cfg(not(windows))]
    let _ = task;
}
