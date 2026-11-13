//! Backend-agnostic toplevel windows and the registry the core keeps of them.

use std::collections::HashMap;

/// X11 XID, or whatever stable identifier a Wayland backend assigns.
pub type WindowId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub id: WindowId,
    /// Owning process; 0 if unknown.
    pub pid: i32,
    /// X11 WM_NAME / Wayland toplevel title.
    pub title: Option<String>,
    /// X11 WM_CLASS instance; Wayland app_id.
    pub wm_class: Option<String>,
    /// X11 WM_CLASS class; Wayland app_id.
    pub wm_class_group: Option<String>,
    /// Wayland app_id; X11 WM_CLASS class.
    pub app_id: Option<String>,
    /// Transient-for / parent toplevel; 0 if none.
    pub parent: WindowId,
    /// A "main" (normal or dialog) toplevel window.
    pub is_normal: bool,
    /// PID was resolved heuristically.
    pub pid_guessed: bool,
}

impl Window {
    pub fn new(id: WindowId) -> Self {
        Window {
            id,
            pid: 0,
            title: None,
            wm_class: None,
            wm_class_group: None,
            app_id: None,
            parent: 0,
            is_normal: true,
            pid_guessed: false,
        }
    }

    /// Wayland-style window: app_id stands for both WM_CLASS parts.
    pub fn wayland(id: WindowId, pid: i32, app_id: Option<&str>, title: Option<&str>) -> Self {
        let app = app_id.map(str::to_owned);
        Window {
            pid,
            title: title.map(str::to_owned),
            wm_class: app.clone(),
            wm_class_group: app.clone(),
            app_id: app,
            ..Window::new(id)
        }
    }
}

/// Windows reported by the active backend, plus the focused one.
#[derive(Default)]
pub struct Registry {
    windows: HashMap<WindowId, Window>,
    active: WindowId,
}

impl Registry {
    pub fn put(&mut self, window: Window) {
        if window.id != 0 {
            self.windows.insert(window.id, window);
        }
    }

    pub fn remove(&mut self, id: WindowId) -> Option<Window> {
        if id == self.active {
            self.active = 0;
        }
        self.windows.remove(&id)
    }

    pub fn get(&self, id: WindowId) -> Option<&Window> {
        if id == 0 {
            return None;
        }
        self.windows.get(&id)
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Window> {
        self.windows.values()
    }

    pub fn active_id(&self) -> WindowId {
        self.active
    }

    /// Set the focused window; returns the previously focused id.
    pub fn set_active(&mut self, id: WindowId) -> WindowId {
        std::mem::replace(&mut self.active, id)
    }

    /// Resolve transient/dialog windows to their main window; None if the
    /// result isn't a main window.
    pub fn main_window(&self, id: WindowId) -> Option<&Window> {
        let mut window = self.get(id)?;
        for _ in 0..16 {
            if window.parent == 0 {
                break;
            }
            match self.get(window.parent) {
                Some(parent) if parent.id != window.id => window = parent,
                _ => break,
            }
        }
        window.is_normal.then_some(window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_window_resolution() {
        let mut reg = Registry::default();
        reg.put(Window::new(10));
        reg.put(Window {
            parent: 10,
            ..Window::new(11)
        });
        reg.put(Window {
            parent: 11,
            ..Window::new(12)
        });
        reg.put(Window {
            is_normal: false,
            ..Window::new(13)
        });
        assert_eq!(reg.main_window(12).unwrap().id, 10);
        assert_eq!(reg.main_window(11).unwrap().id, 10);
        assert!(reg.main_window(13).is_none());
        assert!(reg.main_window(99).is_none());

        // Cycles don't hang
        reg.put(Window {
            parent: 12,
            ..Window::new(10)
        });
        assert!(reg.main_window(12).is_some());

        // Replacing keeps a single entry; removing the active one clears focus
        reg.put(Window {
            pid: 2,
            ..Window::new(11)
        });
        assert_eq!(reg.len(), 4);
        reg.set_active(11);
        reg.remove(11);
        assert_eq!(reg.active_id(), 0);
        assert_eq!(reg.len(), 3);
    }
}
