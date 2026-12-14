use async_trait::async_trait;
use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
};

use input_event::{Event, KeyboardEvent, PointerEvent};

pub use self::error::{EmulationCreationError, EmulationError, InputEmulationError};

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

#[cfg(wlroots)]
mod wlroots;

#[cfg(rdp)]
mod xdg_desktop_portal;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

/// fallback input emulation (logs events)
mod dummy;
mod error;

pub type EmulationHandle = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(wlroots)]
    Wlroots,
    #[cfg(libei)]
    Libei,
    #[cfg(rdp)]
    Xdp,
    #[cfg(x11)]
    X11,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(wlroots)]
            Backend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei)]
            Backend::Libei => write!(f, "libei"),
            #[cfg(rdp)]
            Backend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "macos"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InputConfig {
    pub invert_scroll: bool,
    pub mouse_sensitivity: f64,
    pub scroll_sensitivity: f64,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            invert_scroll: false,
            mouse_sensitivity: 1.0,
            scroll_sensitivity: 1.0,
        }
    }
}

/// fractional part of scaled discrete scroll events, carried over
/// to the next event of the same axis so that no distance is lost
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ScrollRemainder([f64; 2]);

impl ScrollRemainder {
    /// scale a discrete (v120) scroll value, returning the integral part
    fn scale(&mut self, axis: u8, value: i32, factor: f64) -> i32 {
        let remainder = &mut self.0[usize::from(axis != 0)];
        let scaled = f64::from(value) * factor + *remainder;
        let integral = scaled.trunc();
        *remainder = scaled - integral;
        integral as i32
    }
}

/// apply the configured transformations to a received event.
/// Returns `None` if nothing is left to emulate.
fn post_process_event(
    event: Event,
    config: InputConfig,
    scroll_remainder: &mut ScrollRemainder,
) -> Option<Event> {
    let scroll_direction = if config.invert_scroll { -1.0 } else { 1.0 };
    let scroll_factor = scroll_direction * config.scroll_sensitivity;
    let event = match event {
        Event::Pointer(PointerEvent::Motion { time, dx, dy }) => {
            Event::Pointer(PointerEvent::Motion {
                time,
                dx: dx * config.mouse_sensitivity,
                dy: dy * config.mouse_sensitivity,
            })
        }
        Event::Pointer(PointerEvent::AxisDiscrete120 { axis, value }) if scroll_factor != 1.0 => {
            let value = scroll_remainder.scale(axis, value, scroll_factor);
            if value == 0 {
                // less than one unit: accumulated in the remainder
                return None;
            }
            Event::Pointer(PointerEvent::AxisDiscrete120 { axis, value })
        }
        Event::Pointer(PointerEvent::Axis { time, axis, value }) if scroll_factor != 1.0 => {
            Event::Pointer(PointerEvent::Axis {
                time,
                axis,
                value: value * scroll_factor,
            })
        }
        _ => event,
    };
    Some(event)
}

pub struct InputEmulation {
    emulation: Box<dyn Emulation>,
    handles: HashSet<EmulationHandle>,
    input_config: InputConfig,
    scroll_remainder: ScrollRemainder,
    pressed_keys: HashMap<EmulationHandle, HashSet<u32>>,
}

impl InputEmulation {
    async fn with_backend(
        backend: Backend,
        input_config: InputConfig,
    ) -> Result<InputEmulation, EmulationCreationError> {
        let emulation: Box<dyn Emulation> = match backend {
            #[cfg(wlroots)]
            Backend::Wlroots => Box::new(wlroots::WlrootsEmulation::new()?),
            #[cfg(libei)]
            Backend::Libei => Box::new(libei::LibeiEmulation::new().await?),
            #[cfg(x11)]
            Backend::X11 => Box::new(x11::X11Emulation::new()?),
            #[cfg(rdp)]
            Backend::Xdp => Box::new(xdg_desktop_portal::DesktopPortalEmulation::new().await?),
            #[cfg(windows)]
            Backend::Windows => Box::new(windows::WindowsEmulation::new()?),
            #[cfg(target_os = "macos")]
            Backend::MacOs => Box::new(macos::MacOSEmulation::new()?),
            Backend::Dummy => Box::new(dummy::DummyEmulation::new()),
        };
        Ok(Self {
            emulation,
            input_config,
            scroll_remainder: ScrollRemainder::default(),
            handles: HashSet::new(),
            pressed_keys: HashMap::new(),
        })
    }

    pub async fn new(
        backend: Option<Backend>,
        input_config: InputConfig,
    ) -> Result<InputEmulation, EmulationCreationError> {
        if let Some(backend) = backend {
            let b = Self::with_backend(backend, input_config).await;
            if b.is_ok() {
                log::info!("using emulation backend: {backend}");
            }
            return b;
        }

        for backend in [
            #[cfg(wlroots)]
            Backend::Wlroots,
            #[cfg(libei)]
            Backend::Libei,
            #[cfg(rdp)]
            Backend::Xdp,
            #[cfg(x11)]
            Backend::X11,
            #[cfg(windows)]
            Backend::Windows,
            #[cfg(target_os = "macos")]
            Backend::MacOs,
            Backend::Dummy,
        ] {
            match Self::with_backend(backend, input_config).await {
                Ok(b) => {
                    log::info!("using emulation backend: {backend}");
                    return Ok(b);
                }
                Err(e) if e.cancelled_by_user() => return Err(e),
                Err(e) => log::warn!("{e}"),
            }
        }

        Err(EmulationCreationError::NoAvailableBackend)
    }

    pub async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        let Some(event) = post_process_event(event, self.input_config, &mut self.scroll_remainder)
        else {
            return Ok(());
        };
        match event {
            Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
                // prevent double pressed / released keys
                if self.update_pressed_keys(handle, key, state) {
                    self.emulation.consume(event, handle).await?;
                }
                Ok(())
            }
            _ => self.emulation.consume(event, handle).await,
        }
    }

    pub async fn create(&mut self, handle: EmulationHandle) -> bool {
        if self.handles.insert(handle) {
            self.pressed_keys.insert(handle, HashSet::new());
            self.emulation.create(handle).await;
            true
        } else {
            false
        }
    }

    pub async fn destroy(&mut self, handle: EmulationHandle) {
        let _ = self.release_keys(handle).await;
        if self.handles.remove(&handle) {
            self.pressed_keys.remove(&handle);
            self.emulation.destroy(handle).await
        }
    }

    pub async fn terminate(&mut self) {
        for handle in self.handles.iter().cloned().collect::<Vec<_>>() {
            self.destroy(handle).await
        }
        self.emulation.terminate().await
    }

    pub async fn release_keys(&mut self, handle: EmulationHandle) -> Result<(), EmulationError> {
        if let Some(keys) = self.pressed_keys.get_mut(&handle) {
            let keys = keys.drain().collect::<Vec<_>>();
            for key in keys {
                let event = Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state: 0,
                });
                self.emulation.consume(event, handle).await?;
                if let Ok(key) = input_event::scancode::Linux::try_from(key) {
                    log::warn!("releasing stuck key: {key:?}");
                }
            }
        }

        let event = Event::Keyboard(KeyboardEvent::Modifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        });
        self.emulation.consume(event, handle).await?;
        Ok(())
    }

    pub fn has_pressed_keys(&self, handle: EmulationHandle) -> bool {
        self.pressed_keys
            .get(&handle)
            .is_some_and(|p| !p.is_empty())
    }

    pub fn update_config(&mut self, input_config: InputConfig) {
        self.input_config = input_config;
        self.scroll_remainder = ScrollRemainder::default();
    }

    /// update the pressed_keys for the given handle
    /// returns whether the event should be processed
    fn update_pressed_keys(&mut self, handle: EmulationHandle, key: u32, state: u8) -> bool {
        let Some(pressed_keys) = self.pressed_keys.get_mut(&handle) else {
            return false;
        };

        if state == 0 {
            // currently pressed => can release
            pressed_keys.remove(&key)
        } else {
            // currently not pressed => can press
            pressed_keys.insert(key)
        }
    }
}

#[async_trait]
trait Emulation: Send {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError>;
    async fn create(&mut self, handle: EmulationHandle);
    async fn destroy(&mut self, handle: EmulationHandle);
    async fn terminate(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_processing_scales_pointer_motion() {
        let event = Event::Pointer(PointerEvent::Motion {
            time: 42,
            dx: 3.0,
            dy: -4.0,
        });
        let config = InputConfig {
            mouse_sensitivity: 1.5,
            ..Default::default()
        };

        assert_eq!(
            post_process_event(event, config, &mut ScrollRemainder::default()),
            Some(Event::Pointer(PointerEvent::Motion {
                time: 42,
                dx: 4.5,
                dy: -6.0,
            }))
        );
    }

    #[test]
    fn post_processing_inverts_continuous_and_discrete_scrolling() {
        let config = InputConfig {
            invert_scroll: true,
            ..Default::default()
        };

        assert_eq!(
            post_process_event(
                Event::Pointer(PointerEvent::Axis {
                    time: 7,
                    axis: 0,
                    value: 2.5,
                }),
                config,
                &mut ScrollRemainder::default(),
            ),
            Some(Event::Pointer(PointerEvent::Axis {
                time: 7,
                axis: 0,
                value: -2.5,
            }))
        );
        assert_eq!(
            post_process_event(
                Event::Pointer(PointerEvent::AxisDiscrete120 {
                    axis: 1,
                    value: 120,
                }),
                config,
                &mut ScrollRemainder::default(),
            ),
            Some(Event::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 1,
                value: -120,
            }))
        );
    }

    #[test]
    fn post_processing_leaves_other_events_unchanged() {
        let event = Event::Pointer(PointerEvent::Button {
            time: 5,
            button: 0x110,
            state: 1,
        });

        assert_eq!(
            post_process_event(
                event,
                InputConfig {
                    invert_scroll: true,
                    mouse_sensitivity: 2.0,
                    scroll_sensitivity: 0.5,
                },
                &mut ScrollRemainder::default(),
            ),
            Some(event)
        );
    }

    #[test]
    fn post_processing_scales_continuous_scrolling() {
        let config = InputConfig {
            scroll_sensitivity: 0.5,
            ..Default::default()
        };

        assert_eq!(
            post_process_event(
                Event::Pointer(PointerEvent::Axis {
                    time: 7,
                    axis: 0,
                    value: 3.0,
                }),
                config,
                &mut ScrollRemainder::default(),
            ),
            Some(Event::Pointer(PointerEvent::Axis {
                time: 7,
                axis: 0,
                value: 1.5,
            }))
        );
    }

    #[test]
    fn post_processing_combines_scroll_sensitivity_and_inversion() {
        let config = InputConfig {
            invert_scroll: true,
            scroll_sensitivity: 0.25,
            ..Default::default()
        };

        assert_eq!(
            post_process_event(
                Event::Pointer(PointerEvent::AxisDiscrete120 {
                    axis: 0,
                    value: 120,
                }),
                config,
                &mut ScrollRemainder::default(),
            ),
            Some(Event::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 0,
                value: -30,
            }))
        );
    }

    #[test]
    fn post_processing_carries_discrete_scroll_remainder_per_axis() {
        let config = InputConfig {
            scroll_sensitivity: 0.4,
            ..Default::default()
        };
        let mut remainder = ScrollRemainder::default();
        let mut scroll = |axis, value| {
            post_process_event(
                Event::Pointer(PointerEvent::AxisDiscrete120 { axis, value }),
                config,
                &mut remainder,
            )
            .map(|e| match e {
                Event::Pointer(PointerEvent::AxisDiscrete120 { value, .. }) => value,
                e => panic!("unexpected event: {e:?}"),
            })
        };

        // 0.4 + 0.4 are dropped, the third event completes one unit
        assert_eq!(scroll(0, 1), None);
        assert_eq!(scroll(0, 1), None);
        assert_eq!(scroll(0, 1), Some(1));
        // the other axis accumulates independently
        assert_eq!(scroll(1, -2), None);
        assert_eq!(scroll(1, -2), Some(-1));
    }
}
