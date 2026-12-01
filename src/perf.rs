//! Performance quand MyStream n'est pas au premier plan (en jeu) : Windows
//! bride les programmes en arrière-plan (minuteur à 15,6 ms, « économie
//! d'énergie » qui ralentit le processeur). Comme OBS, MyStream demande à ne
//! pas être bridé, garde un minuteur à 1 ms et passe en priorité haute, ainsi
//! que les FFmpeg qu'il lance (encodage et relais du multistream).

/// À appeler une fois au démarrage.
pub fn boost_process() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Media::timeBeginPeriod;
        use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass};
        timeBeginPeriod(1);
        let me = GetCurrentProcess();
        no_throttling(me);
        if let Err(e) = SetPriorityClass(me, ABOVE_NORMAL_PRIORITY_CLASS) {
            log::warn!("Priorité haute refusée : {e}");
        }
        gpu_priority(me, "MyStream");
        log::info!("Performance : minuteur 1 ms, pas de bridage en arrière-plan, priorité supérieure à la normale");
    }
}

/// Priorité de MyStream (Paramètres > Général) : supérieure à la normale, ou haute.
pub fn set_priority(_high: bool) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, HIGH_PRIORITY_CLASS, SetPriorityClass};
        let class = if _high { HIGH_PRIORITY_CLASS } else { ABOVE_NORMAL_PRIORITY_CLASS };
        match SetPriorityClass(GetCurrentProcess(), class) {
            Ok(()) => log::info!("Priorité de MyStream : {}", if _high { "haute" } else { "supérieure à la normale" }),
            Err(e) => log::warn!("Priorité refusée : {e}"),
        }
    }
}

/// Priorité sur la carte graphique (comme OBS lancé en administrateur) : quand un jeu
/// sature la carte, la composition et l'encodage du live passent quand même à temps.
/// Windows ne l'accorde qu'aux programmes lancés en administrateur.
#[cfg(windows)]
unsafe fn gpu_priority(process: windows::Win32::Foundation::HANDLE, name: &str) {
    use windows::Wdk::Graphics::Direct3D::{D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMTSetProcessSchedulingPriorityClass};
    let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(process, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH) };
    if status.is_ok() {
        log::info!("{name} : priorité haute sur la carte graphique");
    } else {
        log::info!("{name} : priorité sur la carte graphique non accordée (lancez MyStream en administrateur pour l'obtenir)");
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
        gpu_priority(h, "FFmpeg");
    }
}

/// Fils du rendu et du mixeur : priorité la plus haute, pour garder la cadence en jeu.
pub fn boost_thread() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}
