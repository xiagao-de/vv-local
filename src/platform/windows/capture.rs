//! Desktop Duplication ownership and top-down BGRA frames.
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_11_1,
            },
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::{
                DEVMODEW, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
                EnumDisplayDevicesW, EnumDisplaySettingsExW,
            },
        },
    },
    core::{Interface, PCWSTR},
};

pub(crate) use crate::media::capture::{Screen, Source, SourceGone};
use duplication::Duplication;
mod duplication;
mod inventory;
mod power;
mod recovery;
#[cfg(feature = "host")]
mod warmup;
#[cfg(feature = "host")]
pub(crate) use warmup::{keep_for_reconnect, warm_up};

#[cfg(feature = "host")]
pub(crate) use super::desktop_state::session_locked;

fn active_source_names(targets: Vec<super::display::topology::Target>) -> Option<Vec<String>> {
    if targets
        .iter()
        .any(|t| t.active && t.available && t.source.is_empty())
    {
        return None;
    }
    Some(
        targets
            .into_iter()
            .filter(|t| t.active && t.available)
            .map(|t| t.source)
            .collect(),
    )
}

fn outputs() -> Result<Vec<(IDXGIAdapter1, IDXGIOutput1, Screen)>> {
    let displays = super::display::active_displays().unwrap_or_default();
    // DXGI can retain a desktop output after the last monitor departs. Only
    // trust a complete DisplayConfig inventory; an unavailable query is not
    // evidence that a remote/session display should be removed.
    let active_sources = super::display::topology::Topology::query(true)
        // Liveness needs source identity only. Enumerating every supported mode
        // here stalls the capture thread on its once-per-second refresh.
        .and_then(|topology| topology.metadata())
        .ok()
        .and_then(active_source_names);
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut result = Vec::new();
        let mut adapter_index = 0;
        loop {
            let adapter = match factory.EnumAdapters1(adapter_index) {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.into()),
            };
            adapter_index += 1;
            let mut output_index = 0;
            loop {
                let output = match adapter.EnumOutputs(output_index) {
                    Ok(output) => output,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(error.into()),
                };
                output_index += 1;
                let desc = output.GetDesc()?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let bounds = desc.DesktopCoordinates;
                let width = u32::try_from(bounds.right - bounds.left)?;
                let height = u32::try_from(bounds.bottom - bounds.top)?;
                ensure!(
                    width > 0 && height > 0 && width <= 16384 && height <= 16384,
                    "{}",
                    t().system.capture_invalid_screen_size
                );
                let length = desc
                    .DeviceName
                    .iter()
                    .position(|v| *v == 0)
                    .unwrap_or(desc.DeviceName.len());
                let name = String::from_utf16_lossy(&desc.DeviceName[..length]);
                if active_sources.as_ref().is_some_and(|sources| {
                    !sources
                        .iter()
                        .any(|source| source.eq_ignore_ascii_case(&name))
                }) {
                    tracing::debug!(device=%name,"ignoring DXGI output without an active display target");
                    continue;
                }
                let display = displays.iter().find(|d| d.name == name);
                let display_name = display
                    .map(|d| d.friendly_name.trim().to_owned())
                    .unwrap_or_default();
                let dpi_scale = display
                    .map(|d| d.scale_factor)
                    .filter(|scale| scale.is_finite() && (0.5..=10.0).contains(scale))
                    .map(|scale| (scale * 100.0).round() as u32);
                let mut mode = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let fps = if EnumDisplaySettingsExW(
                    PCWSTR(desc.DeviceName.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut mode,
                    ENUM_DISPLAY_SETTINGS_FLAGS(0),
                )
                .as_bool()
                    && mode.dmDisplayFrequency > 1
                {
                    mode.dmDisplayFrequency
                } else {
                    60
                };
                let identity = display_identity(&name);
                let adapter_luid = adapter.GetDesc1()?.AdapterLuid;
                let adapter_key = (u64::from(adapter_luid.HighPart as u32) << 32)
                    | u64::from(adapter_luid.LowPart);
                let identity_key = identity
                    .clone()
                    .unwrap_or_else(|| format!("{adapter_key:016X}/{name}"));
                result.push((
                    adapter.clone(),
                    output.cast()?,
                    Screen {
                        id: super::display::source_id(&identity_key)?,
                        device_name: name.clone(),
                        display_name,
                        width,
                        height,
                        left: bounds.left,
                        top: bounds.top,
                        primary: bounds.left == 0 && bounds.top == 0,
                        fps,
                        dpi_scale,
                        hdr: output
                            .cast::<IDXGIOutput6>()
                            .ok()
                            .and_then(|o| o.GetDesc1().ok())
                            .is_some_and(|d| {
                                d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                            }),
                        adapter: adapter_key,
                        render_adapter: None,
                        identity,
                    },
                ));
            }
        }
        Ok(result)
    }
}

pub(crate) fn screens() -> Result<Vec<Screen>> {
    #[cfg(feature = "host")]
    if let Some(ipc) = crate::features::host::session0::ipc_video::active() {
        return Ok(ipc.screens());
    }
    Ok(outputs()?
        .into_iter()
        .map(|(_, _, screen)| screen)
        .collect())
}

pub(super) fn display_identity(name: &str) -> Option<String> {
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;
    let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let mut device = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    if !unsafe {
        EnumDisplayDevicesW(
            PCWSTR(name.as_ptr()),
            0,
            &mut device,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
    }
    .as_bool()
    {
        return None;
    }
    let end = device
        .DeviceID
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(device.DeviceID.len());
    (end > 0).then(|| String::from_utf16_lossy(&device.DeviceID[..end]).to_ascii_lowercase())
}
pub(crate) fn refresh(selected: &Screen) -> Result<Screen> {
    let mut found = screens()?
        .into_iter()
        .find(|s| match &selected.identity {
            Some(identity) => s.identity.as_ref() == Some(identity),
            None => s.adapter == selected.adapter && s.device_name == selected.device_name,
        })
        .ok_or(SourceGone)?;
    found.id = selected.id;
    found.render_adapter = selected.render_adapter;
    Ok(found)
}
pub(crate) fn create_device(luid: u64) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    #[cfg(feature = "host")]
    if let Some(device) = warmup::take(luid) {
        let context = unsafe { device.GetImmediateContext() }?;
        return Ok((device, context));
    }
    new_device(luid)
}

fn new_device(luid: u64) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut selected = None;
        for index in 0..64 {
            let adapter = match factory.EnumAdapters1(index) {
                Ok(a) => a,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.into()),
            };
            let id = adapter.GetDesc1()?.AdapterLuid;
            if ((u64::from(id.HighPart as u32) << 32) | u64::from(id.LowPart)) == luid {
                selected = Some(adapter);
                break;
            }
        }
        let adapter = selected.context(t().system.capture_adapter_removed)?;
        let (device, context) = create_d3d11_device(&adapter, true)?;
        super::gpu_scheduling::configure_device(&device);
        Ok((device, context))
    }
}

/// Create a D3D11 device on `adapter` using a 3-tier hardware fallback
/// (`DISABLE_GPU_TIMEOUT` + FL 11_1/11_0 -> `VIDEO_SUPPORT` -> `BGRA_SUPPORT`),
/// falling back to WARP for GDI + software encoding when `allow_warp` is true.
pub(super) fn create_d3d11_device(
    adapter: &IDXGIAdapter1,
    allow_warp: bool,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let attempts = [
            (
                D3D11_CREATE_DEVICE_BGRA_SUPPORT
                    | D3D11_CREATE_DEVICE_VIDEO_SUPPORT
                    | D3D11_CREATE_DEVICE_DISABLE_GPU_TIMEOUT,
                levels.as_slice(),
            ),
            (
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                levels.as_slice(),
            ),
            (D3D11_CREATE_DEVICE_BGRA_SUPPORT, &levels[1..]),
        ];
        let mut last_error = None;
        for (flags, attempt_levels) in attempts {
            let (mut device, mut context) = (None, None);
            match D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(attempt_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ) {
                Ok(()) => {
                    if let (Some(device), Some(context)) = (device, context) {
                        return Ok((device, context));
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        ?flags,
                        %error,
                        "D3D11CreateDevice attempt failed; trying next fallback"
                    );
                    last_error = Some(error);
                }
            }
        }
        if !allow_warp {
            return Err(last_error
                .map(anyhow::Error::from)
                .unwrap_or_else(|| anyhow::anyhow!("{}", t().system.capture_create_device_failed)));
        }
        tracing::info!(
            error = ?last_error,
            "adapter D3D11 device unavailable; falling back to WARP"
        );
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels[1..]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        Ok((
            device.context(t().system.capture_create_device_failed)?,
            context.context(t().system.capture_create_context_failed)?,
        ))
    }
}

#[derive(Clone)]
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub texture: ID3D11Texture2D,
    pub captured: std::time::Instant,
    pub is_new: bool,
    pub hdr_metadata: Option<crate::media::video_color::HdrMetadata>,
    pub(crate) _storage: Option<std::sync::Arc<()>>,
}

enum Backend {
    Dxgi(Duplication),
    Gdi(super::gdi::Capture),
    Detached,
}
pub(crate) struct Desktop {
    pub device: ID3D11Device,
    pub screen: Screen,
    pub generation: u64,
    pub available: bool,
    backend: Backend,
    recovery: recovery::Recovery,
    recovery_probe: Option<Box<RecoveryProbe>>,
    refreshed: std::time::Instant,
    inventory: Option<inventory::Refresh>,
    sampler: super::cursor_shape::Sampler,
    pub cursor: Option<super::cursor_shape::Snapshot>,
    #[cfg(feature = "host")]
    input_desktop: Option<super::input::system::Desktop>,
    _power: Option<power::Request>,
    _gpu_scheduling: Option<super::gpu_scheduling::Lease>,
}
impl Desktop {
    /// Open local capture directly. When running as `SYSTEM` inside `session-agent`,
    /// the thread automatically follows `Default` ↔ `Winlogon` input-desktop switches.
    pub fn open_selected(selected: &Screen) -> Result<Self> {
        Self::open_local(selected)
    }
    /// Open local capture for `selected`.
    pub(crate) fn open_local(selected: &Screen) -> Result<Self> {
        #[cfg(feature = "host")]
        let mut input_desktop = if super::host_service::vault::sid(std::process::id())
            .ok()
            .as_deref()
            == Some("S-1-5-18")
        {
            match super::input::system::Desktop::new() {
                Ok(mut ctx) => {
                    if let Ok(Some((desktop, name))) = ctx.changed() {
                        let _ = ctx.switch(desktop, name);
                    }
                    Some(ctx)
                }
                Err(error) => {
                    tracing::debug!(%error, "input desktop tracker unavailable for capture");
                    None
                }
            }
        } else {
            None
        };
        let power = power::Request::new()?;
        let screen = refresh(selected)?;
        let backend = match Duplication::open(&screen.device_name) {
            Ok(capture) => {
                ensure!(
                    capture.screen.identity == screen.identity
                        && capture.screen.adapter == screen.adapter,
                    "{}",
                    t().system.capture_screen_changed_preparing
                );
                Backend::Dxgi(capture)
            }
            Err(error) => {
                tracing::info!(device=%screen.device_name, error=%format!("{error:#}"),
                    "desktop duplication unavailable; selecting GDI");
                Backend::Gdi(super::gdi::Capture::new(&screen)?)
            }
        };
        let device = match &backend {
            Backend::Dxgi(d) => d.device.clone(),
            Backend::Gdi(g) => g.device.clone(),
            Backend::Detached => unreachable!(),
        };
        let recovery = recovery::Recovery::new(
            matches!(backend, Backend::Dxgi(_)),
            std::time::Instant::now(),
        );
        Ok(Self {
            device,
            screen,
            generation: 0,
            available: true,
            backend,
            recovery,
            recovery_probe: None,
            refreshed: std::time::Instant::now(),
            inventory: None,
            sampler: Default::default(),
            cursor: None,
            #[cfg(feature = "host")]
            input_desktop: input_desktop.take(),
            _power: Some(power),
            _gpu_scheduling: Some(super::gpu_scheduling::Lease::new()),
        })
    }
    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            Backend::Dxgi(_) => "DXGI",
            Backend::Gdi(_) => "GDI",
            Backend::Detached => "Detached",
        }
    }
    pub fn hdr_available(&self) -> bool {
        match &self.backend {
            Backend::Dxgi(d) => d.source_hdr.is_some(),
            Backend::Gdi(_) | Backend::Detached => false,
        }
    }
    fn replace(&mut self, backend: Backend) {
        self.recovery_probe = None;
        self.device = match &backend {
            Backend::Dxgi(d) => d.device.clone(),
            Backend::Gdi(g) => g.device.clone(),
            Backend::Detached => return,
        };
        self.backend = backend;
        self.generation = self.generation.wrapping_add(1);
    }
    pub fn next(
        &mut self,
        timeout: u32,
        tier: crate::media::geometry::Tier,
        cursor: bool,
        hdr: bool,
        maximum: (u32, u32),
    ) -> Result<Option<Frame>> {
        #[cfg(feature = "host")]
        if let Some(ctx) = &mut self.input_desktop
            && let Ok(Some((desktop, name))) = ctx.changed()
        {
            self.recovery_probe = None;
            self.backend = Backend::Detached;
            Duplication::invalidate_all();
            if let Err(error) = ctx.switch(desktop, name) {
                tracing::warn!(%error, "capture thread failed to switch input desktop");
                self.available = false;
                return Ok(None);
            }
            tracing::info!(
                ordinary = ctx.ordinary(),
                "capture input desktop changed; rebuilding local backend"
            );
            let reopened = match Duplication::open(&self.screen.device_name) {
                Ok(capture) => Ok(Backend::Dxgi(capture)),
                Err(_) => super::gdi::Capture::new(&self.screen).map(Backend::Gdi),
            };
            match reopened {
                Ok(reopened) => {
                    self.replace(reopened);
                    self.recovery = recovery::Recovery::new(
                        matches!(self.backend, Backend::Dxgi(_)),
                        std::time::Instant::now(),
                    );
                }
                Err(error) => {
                    tracing::debug!(%error, "capture backend rebuild deferred during desktop switch");
                    self.available = false;
                    return Ok(None);
                }
            }
        }
        if matches!(self.backend, Backend::Detached) {
            let reopened = match Duplication::open(&self.screen.device_name) {
                Ok(capture) => Ok(Backend::Dxgi(capture)),
                Err(_) => super::gdi::Capture::new(&self.screen).map(Backend::Gdi),
            };
            match reopened {
                Ok(reopened) => {
                    self.replace(reopened);
                    self.recovery = recovery::Recovery::new(
                        matches!(self.backend, Backend::Dxgi(_)),
                        std::time::Instant::now(),
                    );
                }
                Err(_) => {
                    self.available = false;
                    return Ok(None);
                }
            }
        }
        self.cursor = match self.sampler.sample() {
            Ok(pointer) => Some(pointer),
            Err(error) => {
                tracing::debug!(%error,"host cursor sampling failed");
                None
            }
        };
        let request = super::preprocess::Request {
            tier,
            maximum,
            hdr,
        };
        if let Some(current) = self
            .inventory
            .as_mut()
            .map(inventory::Refresh::poll)
            .transpose()?
            .flatten()
        {
            let current = current?;
            // A presentation-only name change does not invalidate capture resources.
            self.screen.display_name.clone_from(&current.display_name);
            if current != self.screen {
                let mut replacement = Self::open_local(&current)?;
                replacement.generation = self.generation.wrapping_add(1);
                *self = replacement;
            }
        }
        if self.refreshed.elapsed() >= std::time::Duration::from_secs(1) {
            if self.inventory.is_none() {
                self.inventory = Some(inventory::Refresh::new()?);
            }
            self.inventory.as_mut().unwrap().request(&self.screen)?;
            self.refreshed = std::time::Instant::now();
        }
        if matches!(self.backend, Backend::Gdi(_))
            && self.recovery_probe.is_none()
            && self.recovery.due(std::time::Instant::now())
        {
            self.recovery.attempt(std::time::Instant::now());
            if let Ok(preferred) = Duplication::open(&self.screen.device_name) {
                ensure!(
                    preferred.screen.identity == self.screen.identity
                        && preferred.screen.adapter == self.screen.adapter,
                    "{}",
                    t().system.capture_screen_changed_recovering
                );
                self.recovery_probe = Some(Box::new(RecoveryProbe {
                    capture: preferred,
                    expires: std::time::Instant::now() + std::time::Duration::from_secs(1),
                }));
            }
        }
        if let Some(mut probe) = self.recovery_probe.take() {
            // Duplication's first successful acquisition can be pointer-only.
            // Keep the same candidate until a real image arrives; recreating it
            // on every probe can repeatedly discard that initial pointer frame.
            // Zero timeout keeps the GDI stream moving while the candidate waits.
            match probe.capture.next(0, tier, cursor, hdr, maximum) {
                Ok(Some(frame)) => {
                    self.replace(Backend::Dxgi(probe.capture));
                    self.recovery.promoted(std::time::Instant::now());
                    self.available = true;
                    tracing::info!(device=%self.screen.device_name, "DXGI capture resumed after fallback");
                    return Ok(Some(frame));
                }
                Ok(None) if std::time::Instant::now() < probe.expires => {
                    self.recovery_probe = Some(probe);
                }
                Ok(None) => {
                    tracing::debug!(device=%self.screen.device_name, "DXGI recovery candidate did not produce an image before its deadline")
                }
                Err(error) => {
                    tracing::debug!(device=%self.screen.device_name, error=%format!("{error:#}"), "DXGI recovery candidate failed")
                }
            }
        }
        let frame = match &mut self.backend {
            Backend::Dxgi(d) => d.next(timeout, tier, cursor, hdr, maximum),
            Backend::Gdi(g) => g.next(request, cursor).map(Some),
            Backend::Detached => return Ok(None),
        };
        match frame {
            Ok(frame) => {
                if matches!(self.backend, Backend::Dxgi(_)) {
                    self.recovery.healthy(std::time::Instant::now());
                }
                self.available = true;
                Ok(frame)
            }
            Err(error) => {
                self.available = false;
                if error
                    .downcast_ref::<windows::core::Error>()
                    .is_some_and(|e| {
                        e.code() == windows::Win32::Foundation::E_ACCESSDENIED
                            || e.code() == DXGI_ERROR_SESSION_DISCONNECTED
                    })
                {
                    return Ok(None);
                }
                if self.screen.identity.is_none()
                    && error
                        .downcast_ref::<windows::core::Error>()
                        .is_some_and(|e| e.code() == DXGI_ERROR_ACCESS_LOST)
                {
                    return Err(SourceGone.into());
                }
                // Re-establish only the same physical output. Never reselect by
                // a reused enumeration index after unplug/replug or desktop loss.
                let current = refresh(&self.screen)?;
                self.screen.display_name.clone_from(&current.display_name);
                if current != self.screen {
                    // Do not consume a mode change by merely overwriting the
                    // inventory: the backend still owns the previous geometry.
                    let mut replacement = Self::open_local(&current)?;
                    replacement.generation = self.generation.wrapping_add(1);
                    tracing::info!(device=%current.device_name, width=current.width,
                        height=current.height, backend=replacement.backend_name(),
                        "capture source changed during failure; rebuilt selected source");
                    *self = replacement;
                    return Ok(None);
                }
                // A non-timeout acquisition failure disables that candidate and
                // selects GDI. Creating another duplication successfully does
                // not prove it can acquire frames. The existing delayed probe
                // requires a real frame before switching back, avoiding an
                // endless ACCESS_LOST rebuild loop.
                if self.recovery.failed(std::time::Instant::now()) {
                    tracing::info!("DXGI recovery was short-lived; backing off recovery probes");
                }
                let replacement = Backend::Gdi(super::gdi::Capture::new(&self.screen)?);
                tracing::info!(device=%self.screen.device_name,
                    error = %format!("{error:#}"), "selected capture failed; falling back to GDI");
                self.replace(replacement);
                Ok(None)
            }
        }
    }
}

struct RecoveryProbe {
    capture: Duplication,
    expires: std::time::Instant,
}

