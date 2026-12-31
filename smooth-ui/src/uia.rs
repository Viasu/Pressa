//! Server-side UIA fragments for the single native Smooth window. No archive or
//! rendering objects cross COM threads. Invoke is revalidated by the UI loop.
#![allow(non_upper_case_globals, non_snake_case)]
use std::{
    ptr::null_mut,
    sync::{Arc, RwLock},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::ClientToScreen,
        System::{
            Com::SAFEARRAY,
            Ole::{SafeArrayCreateVector, SafeArrayDestroy, SafeArrayPutElement},
            Variant::{VARIANT, VT_I4},
        },
        UI::{
            Accessibility::*,
            Input::KeyboardAndMouse::{IsWindowEnabled, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::{Error, HRESULT, IUnknown, IUnknownImpl, Interface, Result, implement},
};

#[derive(Debug, PartialEq)]
pub struct Node {
    pub name: String,
    pub rect: RECT,
    pub index: Option<usize>,
}

#[derive(Default, Clone)]
struct Snapshot {
    window: usize,
    revision: isize,
    nodes: Arc<[Node]>,
    focus: Option<usize>,
    pending_focus: Option<Option<usize>>,
}
static TREE: RwLock<Option<Snapshot>> = RwLock::new(None);
fn unavailable() -> Error {
    Error::from_hresult(HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32))
}
fn snapshot(window: usize) -> Result<Snapshot> {
    TREE.read()
        .map_err(|_| unavailable())?
        .as_ref()
        .filter(|t| t.window == window)
        .cloned()
        .ok_or_else(unavailable)
}

impl Snapshot {
    fn accepts(&self, index: usize, revision: isize) -> bool {
        self.revision == revision && self.nodes.iter().any(|n| n.index == Some(index))
    }
}

pub fn valid(hwnd: HWND, w: WPARAM, l: LPARAM) -> bool {
    snapshot(hwnd.0 as usize).is_ok_and(|t| t.accepts(w.0, l.0))
}

fn preserved_focus(old_nodes: &[Node], new_nodes: &[Node], focus: Option<usize>) -> Option<usize> {
    let idx = focus?;
    let old = old_nodes.iter().find(|n| n.index == Some(idx))?;
    let new = new_nodes.iter().find(|n| n.index == Some(idx))?;
    (old.name == new.name).then_some(idx)
}

pub fn update(hwnd: HWND, nodes: Vec<Node>) {
    let window = hwnd.0 as usize;
    {
        let Ok(mut guard) = TREE.write() else { return };
        let t = guard.get_or_insert_with(Snapshot::default);
        if t.window == window && t.nodes.as_ref() == nodes.as_slice() {
            return;
        }
        let next_focus = if t.window == window {
            preserved_focus(&t.nodes, &nodes, t.focus)
        } else {
            None
        };
        if next_focus != t.focus || t.window != window {
            t.pending_focus = None;
        }
        t.window = window;
        t.revision = t.revision.wrapping_add(1);
        t.nodes = nodes.into();
        t.focus = next_focus;
    }
    // UIA may synchronously re-enter the provider. Never notify while holding TREE.
    unsafe {
        if UiaClientsAreListening().as_bool() {
            let _ = UiaRaiseStructureChangedEvent(
                &root(window),
                StructureChangeType_ChildrenInvalidated,
                null_mut(),
                0,
            );
        }
    }
}
pub fn focus(hwnd: HWND, index: Option<usize>) {
    let t = {
        let Ok(mut guard) = TREE.write() else { return };
        let Some(t) = guard.as_mut() else { return };
        if t.window != hwnd.0 as usize {
            return;
        }
        t.pending_focus = None;
        if t.focus == index {
            return;
        }
        t.focus = index;
        t.clone()
    };
    notify_focus(&t);
}
pub fn has_pending_focus(hwnd: HWND) -> bool {
    snapshot(hwnd.0 as usize).is_ok_and(|t| t.pending_focus.is_some())
}
pub fn take_pending_focus(hwnd: HWND, w: WPARAM) -> Option<Option<usize>> {
    let index = (w.0 != ROOT_FOCUS).then_some(w.0);
    let Ok(mut guard) = TREE.write() else {
        return None;
    };
    let t = guard.as_mut().filter(|t| t.window == hwnd.0 as usize)?;
    if t.pending_focus != Some(index) {
        return None;
    }
    if index.is_some_and(|i| !t.nodes.iter().any(|n| n.index == Some(i))) {
        t.pending_focus = None;
        return None;
    }
    t.pending_focus = None;
    Some(index)
}
pub fn notify_request(hwnd: HWND) {
    if let Ok(t) = snapshot(hwnd.0 as usize) {
        notify_focus(&t);
    }
}
fn notify_focus(t: &Snapshot) {
    if let Some(i) = t.focus
        && let Some(slot) = t.nodes.iter().position(|n| n.index == Some(i))
        && let Ok(provider) = child(t, slot).and_then(|p| p.cast::<IRawElementProviderSimple>())
    {
        unsafe {
            if UiaClientsAreListening().as_bool() {
                let _ = UiaRaiseAutomationEvent(&provider, UIA_AutomationFocusChangedEventId);
            }
        }
    }
}
pub fn disconnect(hwnd: HWND) {
    if let Ok(mut guard) = TREE.write() {
        *guard = None;
    }
    unsafe {
        UiaReturnRawElementProvider(hwnd, WPARAM(0), LPARAM(0), None);
    }
}
pub fn get_object(hwnd: HWND, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if l.0 as i32 == UiaRootObjectId && snapshot(hwnd.0 as usize).is_ok() {
            UiaReturnRawElementProvider(hwnd, w, l, &root(hwnd.0 as usize))
        } else {
            DefWindowProcW(hwnd, WM_GETOBJECT, w, l)
        }
    }
}

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot
)]
struct Root {
    window: usize,
}
fn root(window: usize) -> IRawElementProviderSimple {
    Root { window }.into()
}

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IInvokeProvider
)]
struct Child {
    tree: Snapshot,
    slot: usize,
}
fn child(tree: &Snapshot, slot: usize) -> Result<IRawElementProviderFragment> {
    if slot >= tree.nodes.len() {
        return Err(Error::empty());
    }
    Ok(Child {
        tree: tree.clone(),
        slot,
    }
    .into())
}
// windows-core represents an absent optional COM interface with S_OK and
// a null result. Error::empty() converts to S_OK in generated COM thunks.
fn absent<T>() -> Result<T> {
    Err(Error::empty())
}
fn screen_origin(window: usize) -> Result<POINT> {
    let mut p = POINT::default();
    if unsafe { ClientToScreen(HWND(window as _), &mut p) }.as_bool() {
        Ok(p)
    } else {
        Err(unavailable())
    }
}
fn bounds(r: RECT, origin: POINT) -> UiaRect {
    UiaRect {
        left: f64::from(r.left + origin.x),
        top: f64::from(r.top + origin.y),
        width: f64::from(r.right - r.left),
        height: f64::from(r.bottom - r.top),
    }
}
// GetFocus() only sees the caller's input queue. UIA can query us from
// another COM thread, so read the foreground thread's actual keyboard target.
fn keyboard_target(hwnd: HWND) -> bool {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetGUIThreadInfo(0, &mut info).is_ok() && info.hwndFocus == hwnd && info.hwndActive == hwnd
    }
}
pub const REQUEST_FOCUS: u32 = WM_APP + 5;
pub const ROOT_FOCUS: usize = usize::MAX;
fn request_focus(tree: &Snapshot, index: Option<usize>) -> Result<()> {
    let mut accepted = 0;
    let hwnd = HWND(tree.window as _);
    unsafe {
        if !IsWindowEnabled(hwnd).as_bool() {
            return Err(Error::from_hresult(HRESULT(UIA_E_ELEMENTNOTENABLED as i32)));
        }
        let sent = SendMessageTimeoutW(
            hwnd,
            REQUEST_FOCUS,
            WPARAM(index.unwrap_or(ROOT_FOCUS)),
            LPARAM(tree.revision),
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            1500,
            Some(&mut accepted),
        );
        if sent.0 == 0 || accepted != 1 {
            return Err(Error::from_hresult(HRESULT(UIA_E_INVALIDOPERATION as i32)));
        }
    }
    Ok(())
}
// Only Win32 focus and the snapshot change synchronously. Animation and UIA
// notifications stay outside WndProc to avoid reentering clients under a lock.
pub fn accept_focus(hwnd: HWND, w: WPARAM, l: LPARAM) -> LRESULT {
    let index = (w.0 != ROOT_FOCUS).then_some(w.0);
    if !snapshot(hwnd.0 as usize)
        .is_ok_and(|t| t.revision == l.0 && index.is_none_or(|i| t.accepts(i, l.0)))
    {
        return LRESULT(0);
    }
    unsafe {
        if !IsWindowEnabled(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return LRESULT(0);
        }
        if GetForegroundWindow() != hwnd {
            let _ = SetForegroundWindow(hwnd);
        }
        let _ = SetFocus(Some(hwnd));
        if !keyboard_target(hwnd) {
            #[cfg(test)]
            eprintln!(
                "Window focus unavailable: visible={} foreground={} enabled={}",
                IsWindowVisible(hwnd).as_bool(),
                GetForegroundWindow() == hwnd,
                IsWindowEnabled(hwnd).as_bool()
            );
            return LRESULT(0);
        }
        let Ok(mut guard) = TREE.write() else {
            return LRESULT(0);
        };
        let Some(tree) = guard
            .as_mut()
            .filter(|t| t.window == hwnd.0 as usize && t.revision == l.0)
        else {
            return LRESULT(0);
        };
        if PostMessageW(Some(hwnd), super::host::FOCUS, w, l).is_err() {
            return LRESULT(0);
        }
        tree.focus = index;
        tree.pending_focus = Some(index);
    }
    LRESULT(1)
}
fn property(window: usize, id: UIA_PROPERTY_ID, node: Option<&Node>) -> VARIANT {
    let hwnd = HWND(window as _);
    let button = node.is_some_and(|n| n.index.is_some());
    match id {
        UIA_ControlTypePropertyId => if node.is_none() {
            UIA_WindowControlTypeId
        } else if button {
            UIA_ButtonControlTypeId
        } else {
            UIA_TextControlTypeId
        }
        .0
        .into(),
        UIA_NamePropertyId => node.map_or("Pressa", |n| n.name.as_str()).into(),
        UIA_FrameworkIdPropertyId => "PineZip.Smooth".into(),
        UIA_IsControlElementPropertyId | UIA_IsContentElementPropertyId => true.into(),
        UIA_IsEnabledPropertyId => unsafe { IsWindowEnabled(hwnd) }.as_bool().into(),
        UIA_IsOffscreenPropertyId => unsafe { IsIconic(hwnd) }.as_bool().into(),
        UIA_IsKeyboardFocusablePropertyId => (node.is_none() || button).into(),
        UIA_HasKeyboardFocusPropertyId => {
            let focus = snapshot(window).ok().and_then(|t| t.focus);
            ((node.is_none() || button)
                && node.and_then(|n| n.index) == focus
                && keyboard_target(hwnd))
            .into()
        }
        UIA_IsInvokePatternAvailablePropertyId => button.into(),
        UIA_NativeWindowHandlePropertyId if node.is_none() => (window as i32).into(),
        _ => VARIANT::default(),
    }
}

impl IRawElementProviderSimple_Impl for Root_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }
    fn GetPatternProvider(&self, _: UIA_PATTERN_ID) -> Result<IUnknown> {
        absent()
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
        snapshot(self.window)?;
        Ok(property(self.window, id, None))
    }
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        unsafe { UiaHostProviderFromHwnd(HWND(self.window as _)) }
    }
}

impl IRawElementProviderFragment_Impl for Root_Impl {
    fn Navigate(&self, d: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let t = snapshot(self.window)?;
        match d {
            NavigateDirection_FirstChild => child(&t, 0),
            NavigateDirection_LastChild => child(&t, t.nodes.len().saturating_sub(1)),
            _ => absent(),
        }
    }
    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        Ok(null_mut())
    }
    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let mut r = RECT::default();
        unsafe { GetWindowRect(HWND(self.window as _), &mut r)? }
        Ok(bounds(r, POINT::default()))
    }
    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(null_mut())
    }
    fn SetFocus(&self) -> Result<()> {
        request_focus(&snapshot(self.window)?, None)
    }
    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        Ok(self.to_interface())
    }
}
impl IRawElementProviderFragmentRoot_Impl for Root_Impl {
    fn ElementProviderFromPoint(&self, x: f64, y: f64) -> Result<IRawElementProviderFragment> {
        let t = snapshot(self.window)?;
        let origin = screen_origin(self.window)?;
        let x = x - f64::from(origin.x);
        let y = y - f64::from(origin.y);
        for (i, n) in t.nodes.iter().enumerate() {
            let r = n.rect;
            if x >= r.left.into() && x < r.right.into() && y >= r.top.into() && y < r.bottom.into()
            {
                return child(&t, i);
            }
        }
        Ok(self.to_interface())
    }
    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        if keyboard_target(HWND(self.window as _)) {
            let t = snapshot(self.window)?;
            if let Some(i) = t.focus
                && let Some(slot) = t.nodes.iter().position(|n| n.index == Some(i))
            {
                return child(&t, slot);
            }
            Ok(self.to_interface())
        } else {
            absent()
        }
    }
}

impl Child {
    fn current(&self) -> Result<&Node> {
        let t = snapshot(self.tree.window)?;
        if t.revision != self.tree.revision {
            return Err(unavailable());
        }
        self.tree.nodes.get(self.slot).ok_or_else(unavailable)
    }
}
impl IRawElementProviderSimple_Impl for Child_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }
    fn GetPatternProvider(&self, id: UIA_PATTERN_ID) -> Result<IUnknown> {
        if id == UIA_InvokePatternId && self.current()?.index.is_some() {
            let pattern: IInvokeProvider = self.to_interface();
            pattern.cast()
        } else {
            absent()
        }
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
        Ok(property(self.tree.window, id, Some(self.current()?)))
    }
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        absent()
    }
}
impl IRawElementProviderFragment_Impl for Child_Impl {
    fn Navigate(&self, d: NavigateDirection) -> Result<IRawElementProviderFragment> {
        self.current()?;
        match d {
            NavigateDirection_Parent => root(self.tree.window).cast(),
            NavigateDirection_NextSibling => child(&self.tree, self.slot + 1),
            NavigateDirection_PreviousSibling if self.slot > 0 => child(&self.tree, self.slot - 1),
            _ => absent(),
        }
    }
    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        let id = [
            UiaAppendRuntimeId as i32,
            self.tree.revision as i32,
            self.slot as i32,
        ];
        unsafe {
            let array = SafeArrayCreateVector(VT_I4, 0, id.len() as u32);
            if array.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            for (i, item) in id.iter().enumerate() {
                if let Err(err) =
                    SafeArrayPutElement(array, &(i as i32), std::ptr::from_ref(item).cast())
                {
                    let _ = SafeArrayDestroy(array);
                    return Err(err);
                }
            }
            Ok(array)
        }
    }
    fn BoundingRectangle(&self) -> Result<UiaRect> {
        Ok(bounds(
            self.current()?.rect,
            screen_origin(self.tree.window)?,
        ))
    }
    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(null_mut())
    }
    fn SetFocus(&self) -> Result<()> {
        let i = self
            .current()?
            .index
            .ok_or_else(|| Error::from_hresult(HRESULT(UIA_E_NOTSUPPORTED as i32)))?;
        request_focus(&self.tree, Some(i))
    }
    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        root(self.tree.window).cast()
    }
}
impl IInvokeProvider_Impl for Child_Impl {
    fn Invoke(&self) -> Result<()> {
        let index = self
            .current()?
            .index
            .ok_or_else(|| Error::from_hresult(HRESULT(UIA_E_NOTSUPPORTED as i32)))?;
        let hwnd = HWND(self.tree.window as _);
        unsafe {
            if !IsWindowEnabled(hwnd).as_bool() {
                return Err(Error::from_hresult(HRESULT(UIA_E_ELEMENTNOTENABLED as i32)));
            }
            PostMessageW(
                Some(hwnd),
                WM_APP + 2,
                WPARAM(index),
                LPARAM(self.tree.revision),
            )
        }
    }
}

#[cfg(test)]
pub fn focused_control(hwnd: HWND) -> Option<usize> {
    snapshot(hwnd.0 as usize).ok()?.focus
}

#[cfg(test)]
pub fn invoke_control(hwnd: HWND, index: usize) -> Result<String> {
    let tree = snapshot(hwnd.0 as usize)?;
    let slot = tree
        .nodes
        .iter()
        .position(|n| n.index == Some(index))
        .ok_or_else(unavailable)?;
    let node = &tree.nodes[slot];
    assert!(node.rect.right > node.rect.left && node.rect.bottom > node.rect.top);
    let name = node.name.clone();
    assert!(!name.is_empty());
    let provider: IInvokeProvider = Child { tree, slot }.into();
    unsafe {
        provider.cast::<IRawElementProviderFragment>()?.SetFocus()?;
        provider.Invoke()?;
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invoke_rejects_reused_indices_and_non_actions() {
        let tree = Snapshot {
            window: 1,
            revision: 17,
            focus: None,
            pending_focus: None,
            nodes: Arc::from([
                Node {
                    name: "状态".into(),
                    rect: RECT::default(),
                    index: None,
                },
                Node {
                    name: "打开".into(),
                    rect: RECT::default(),
                    index: Some(6),
                },
            ]),
        };
        assert!(tree.accepts(6, 17));
        assert!(!tree.accepts(6, 16));
        assert!(!tree.accepts(0, 17));
        assert!(!tree.accepts(1, 17));
    }

    #[test]
    fn bounds_use_physical_pixels_on_negative_origin_monitor() {
        let r = bounds(
            RECT {
                left: 125,
                top: 50,
                right: 425,
                bottom: 100,
            },
            POINT { x: -1920, y: -90 },
        );
        assert_eq!(
            (r.left, r.top, r.width, r.height),
            (-1795., -40., 300., 50.)
        );
    }

    #[test]
    fn preserved_focus_keeps_matching_control_and_drops_replaced_control() {
        let old = [
            Node {
                name: "状态 A".into(),
                rect: RECT::default(),
                index: None,
            },
            Node {
                name: "下一页".into(),
                rect: RECT::default(),
                index: Some(2),
            },
        ];
        let same_control = [
            Node {
                name: "状态 B".into(),
                rect: RECT::default(),
                index: None,
            },
            Node {
                name: "下一页".into(),
                rect: RECT::default(),
                index: Some(2),
            },
        ];
        let replaced_control = [
            Node {
                name: "状态 B".into(),
                rect: RECT::default(),
                index: None,
            },
            Node {
                name: "上一页".into(),
                rect: RECT::default(),
                index: Some(2),
            },
        ];
        assert_eq!(preserved_focus(&old, &same_control, Some(2)), Some(2));
        assert_eq!(preserved_focus(&old, &replaced_control, Some(2)), None);
        assert_eq!(preserved_focus(&old, &same_control, Some(9)), None);
        assert_eq!(preserved_focus(&old, &same_control, None), None);
    }

    #[test]
    fn pending_focus_survives_same_control_update_and_rejects_stale_message() {
        let hwnd = HWND(0x7001usize as _);
        let nodes_a = vec![
            Node {
                name: "状态 A".into(),
                rect: RECT::default(),
                index: None,
            },
            Node {
                name: "下一页".into(),
                rect: RECT::default(),
                index: Some(1),
            },
            Node {
                name: "设置".into(),
                rect: RECT::default(),
                index: Some(2),
            },
        ];
        {
            let Ok(mut guard) = TREE.write() else {
                panic!("TREE poisoned");
            };
            *guard = Some(Snapshot {
                window: hwnd.0 as usize,
                revision: 1,
                nodes: nodes_a.into(),
                focus: Some(2),
                pending_focus: Some(Some(2)),
            });
        }
        // Status text changes, focused button stays the same.
        let nodes_b = vec![
            Node {
                name: "状态 B".into(),
                rect: RECT::default(),
                index: None,
            },
            Node {
                name: "下一页".into(),
                rect: RECT::default(),
                index: Some(1),
            },
            Node {
                name: "设置".into(),
                rect: RECT::default(),
                index: Some(2),
            },
        ];
        update(hwnd, nodes_b);
        assert!(has_pending_focus(hwnd));
        assert_eq!(take_pending_focus(hwnd, WPARAM(1)), None);
        assert_eq!(take_pending_focus(hwnd, WPARAM(2)), Some(Some(2)));
        assert!(!has_pending_focus(hwnd));
        assert_eq!(take_pending_focus(hwnd, WPARAM(2)), None);
        // Clean up global state.
        if let Ok(mut guard) = TREE.write() {
            *guard = None;
        }
    }
}
