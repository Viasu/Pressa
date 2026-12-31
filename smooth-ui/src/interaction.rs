//! Pointer routing shared by the Win32 host and native interaction tests.
use crate::{Action, Page, State, rect, worker::Request};
use std::path::PathBuf;
use windows::{
    Win32::{Foundation::HWND, UI::WindowsAndMessaging::*},
    core::{HSTRING, Result as WinResult},
};

pub fn outside_settings(state: &State, x: f32, y: f32) -> bool {
    let (w, h) = crate::view::dimensions(state);
    state.page == Page::Settings && y >= 68. && !rect(24., 68., w - 48., h - 130.).contains(x, y)
}

pub fn on_sidebar(state: &State, x: f32, y: f32) -> bool {
    state.page == Page::Browse
        && state.doc.is_some()
        && crate::view::browser_layout(state).sidebar.is_some_and(|r| r.contains(x, y))
}

struct Menu(HMENU);
impl Drop for Menu {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}
const PANELS: [(&str, Action); 3] = [
    ("归档目录", Action::Sidebar),
    ("最近打开", Action::RecentPanel),
    ("预览", Action::Inspector),
];
fn panel_menu(state: &State) -> WinResult<Menu> {
    let flags = [
        state.prefs.show_sidebar,
        state.prefs.show_recent_sidebar,
        state.inspector_visible(),
    ];
    let menu = Menu(unsafe { CreatePopupMenu()? });
    for (i, (label, _)) in PANELS.iter().enumerate() {
        let check = if flags[i] { MF_CHECKED } else { MF_UNCHECKED };
        unsafe {
            AppendMenuW(menu.0, MF_STRING | check, i + 1, &HSTRING::from(*label))?;
        }
    }
    Ok(menu)
}

pub fn select_panel(hwnd: HWND, state: &State, x: i32, y: i32) -> WinResult<Option<Action>> {
    let menu = panel_menu(state)?;
    let id = unsafe {
        TrackPopupMenu(
            menu.0,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            x,
            y,
            None,
            hwnd,
            None,
        )
    }
    .0;
    Ok(PANELS.get((id - 1) as usize).map(|item| item.1))
}

#[derive(Default)]
pub enum Pointer {
    #[default]
    Idle,
    Down {
        action: Action,
        start: (f32, f32),
        revision: u64,
    },
    Local {
        index: usize,
        revision: u64,
    },
}

pub enum Release {
    Click(Action),
    Extract(usize),
}
impl Release {
    pub fn dispatch(
        self,
        state: &mut State,
        pick: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<Action> {
        match self {
            Self::Click(a) => Some(a),
            Self::Extract(i) => {
                if !state.e.busy()
                    && let Some(dir) = pick()
                {
                    state.e.start(Request::ExtractItem(i, dir));
                    state.sync();
                }
                None
            }
        }
    }
}
impl Pointer {
    pub fn down(&mut self, state: &State, action: Action, x: f32, y: f32) {
        *self = Self::Down {
            action,
            start: (x, y),
            revision: state.e.revision,
        };
    }

    pub fn moving(&mut self, state: &State, x: f32, y: f32, ctrl: bool) -> Option<Request> {
        let Self::Down {
            action,
            start: (sx, sy),
            revision,
        } = *self
        else {
            return None;
        };
        if (sx - x).hypot(sy - y) <= 6. || revision != state.e.revision || state.e.busy() {
            return None;
        }
        let request = match action {
            Action::Folder(id) => {
                let node = state.e.tree.node(id)?;
                if node.full_path.is_empty() {
                    return None;
                }
                Request::DragDirectory(node.full_path.clone())
            }
            Action::Row(i) => {
                let row = state.rows.get(i)?;
                if ctrl && let Some(index) = row.entry_index {
                    *self = Self::Local { index, revision };
                    return None;
                }
                if row.is_virtual_dir {
                    Request::DragDirectory(row.dir_path.clone())
                } else {
                    Request::Drag(row.entry_index?)
                }
            }
            _ => return None,
        };
        // OLE can consume the physical button-up. Release our pending click first.
        *self = Self::Idle;
        Some(request)
    }

    pub fn release(&mut self, state: &State, target: Option<Action>) -> Option<Release> {
        match std::mem::take(self) {
            Self::Down {
                action, revision, ..
            } if target == Some(action)
                && (!matches!(
                    action,
                    Action::Row(_) | Action::HomeRow(_) | Action::Select(_) | Action::Folder(_)
                ) || revision == state.e.revision) =>
            {
                Some(Release::Click(action))
            }
            Self::Local { index, revision }
                if target == Some(Action::ExtractSelected) && revision == state.e.revision =>
            {
                Some(Release::Extract(index))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host,
        tests::sample,
        uia, view,
        worker::{Extraction, ZipThreads},
    };
    use anyhow::Result;
    use pinezip::{Archive, ExtractMode, Preview, motw};
    use std::{
        fs,
        io::Write,
        path::Path,
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    };
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn idle(s: &mut State) {
        let start = Instant::now();
        while s.e.busy() {
            assert!(start.elapsed() < Duration::from_secs(15), "{}", s.e.status);
            s.tick();
            std::thread::sleep(Duration::from_millis(2));
        }
        s.sync();
    }
    fn open(path: &Path) -> State {
        let mut s = State::default();
        s.prefs.record_recent = false;
        s.page = Page::Browse;
        s.e.open(path.to_owned());
        idle(&mut s);
        assert!(s.doc.is_some(), "{}", s.e.status);
        s
    }

    #[test]
    fn drag_release_cancels_and_preserves_preview_access() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("drag.zip");
        fs::write(&path, sample(&[("test.txt", b"still open")])?)?;
        let mut s = open(&path);
        let mut pointer = Pointer::Idle;
        let row = Action::Row(0);
        pointer.down(&s, row, 10., 10.);
        assert!(pointer.moving(&s, 12., 12., false).is_none());
        let drag = pointer.moving(&s, 35., 10., false).unwrap();
        assert!(matches!(drag, Request::Drag(0)));
        s.e.start(drag);
        assert!(s.e.busy());
        assert!(pointer.release(&s, Some(row)).is_none());
        s.e.cancel();
        idle(&mut s);
        assert!(s.e.status.contains("已取消"), "{}", s.e.status);
        pointer.down(&s, row, 10., 10.);
        let Some(Release::Click(action)) = pointer.release(&s, Some(row)) else {
            panic!("missing click")
        };
        s.act(action, false, false);
        s.act(Action::PreviewSelected, false, false);
        idle(&mut s);
        assert!(matches!(s.e.preview,Some(Preview::Text(ref text)) if text=="still open"));
        Ok(())
    }

    #[test]
    fn native_drop_without_button_up_clears_pointer_and_allows_next_click() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("drag.zip");
        fs::write(&path, sample(&[("test.txt", b"preview")])?)?;
        let s = open(&path);
        let mut pointer = Pointer::Idle;
        let row = Action::Row(0);
        pointer.down(&s, row, 1., 1.);
        assert!(matches!(
            pointer.moving(&s, 31., 1., false),
            Some(Request::Drag(0))
        ));
        assert!(matches!(pointer, Pointer::Idle));
        pointer.down(&s, row, 1., 1.);
        assert!(matches!(
            pointer.release(&s, Some(row)),
            Some(Release::Click(Action::Row(0)))
        ));
        assert!(matches!(pointer, Pointer::Idle));
        Ok(())
    }

    #[test]
    fn ctrl_drag_to_target_button_commits_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir_in(std::env::current_dir()?)?;
        let path = dir.path().join("tree.zip");
        let mut z = ZipWriter::new(fs::File::create(&path)?);
        z.add_directory("folder/", SimpleFileOptions::default())?;
        z.start_file("folder/a.txt", SimpleFileOptions::default())?;
        z.write_all(b"ctrl drag")?;
        z.finish()?;
        let mut s = open(&path);
        let mut pointer = Pointer::Idle;
        assert_eq!(s.rows[0].display_name, "folder");
        for accept in [false, true] {
            pointer.down(&s, Action::Row(0), 200., 200.);
            assert!(pointer.moving(&s, 220., 200., true).is_none());
            assert!(matches!(pointer, Pointer::Local { index: 0, .. }));
            let target = if accept {
                Action::ExtractSelected
            } else {
                Action::Open
            };
            let release = pointer.release(&s, Some(target));
            if !accept {
                assert!(release.is_none() && !s.e.busy());
                continue;
            }
            release
                .unwrap()
                .dispatch(&mut s, || Some(out.path().to_path_buf()));
        }
        idle(&mut s);
        assert!(s.e.status.contains("已提取到"), "{}", s.e.status);
        assert_eq!(fs::read(out.path().join("folder/a.txt"))?, b"ctrl drag");
        assert_eq!(fs::read_dir(out.path())?.count(), 1);
        assert!(s.filter.dir_path.is_empty());
        Ok(())
    }

    #[test]
    fn extract_selected_to_destination_is_exclusive_and_preserves_zone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let out = tempfile::tempdir_in(std::env::current_dir()?)?;
        let path = dir.path().join("selected.zip");
        fs::write(
            &path,
            sample(&[
                ("sub/selected.txt", b"selected"),
                ("other.txt", b"not selected"),
            ])?,
        )?;
        let zone = "[ZoneTransfer]\r\nZoneId=3\r\n";
        let marked = motw::write_zone(&path, zone)?;
        let mut s = open(&path);
        s.act(Action::Row(0), false, false);
        assert_eq!(s.filter.dir_path, "sub");
        s.act(Action::Row(0), false, false);
        idle(&mut s);
        assert_eq!(s.selected.iter().copied().collect::<Vec<_>>(), vec![0]);
        let extract = Request::ExtractSelected {
            indices: s.selected.iter().copied().collect(),
            extraction: Extraction {
                destination: out.path().to_owned(),
                zip_threads: ZipThreads::Auto,
                conflict: s.options.conflict,
                scan_required: s.options.scan_required,
                mode: ExtractMode::DirectHere,
                open_after: false,
                exit_after: false,
                delete_source_after: false,
            },
        };
        s.e.start(extract.clone());
        idle(&mut s);
        let target = out.path().join("sub/selected.txt");
        assert_eq!(fs::read(&target)?, b"selected");
        assert_eq!(motw::read_zone(&target)?.as_deref(), marked.then_some(zone));
        assert!(!out.path().join("other.txt").exists());
        fs::write(&target, b"keep")?;
        s.e.start(extract);
        idle(&mut s);
        assert!(
            s.e.status.contains("target exists") || s.e.status.contains("目标已存在"),
            "{}",
            s.e.status
        );
        assert_eq!(fs::read(&target)?, b"keep");
        assert_eq!(fs::read_dir(out.path().join("sub"))?.count(), 1);
        Ok(())
    }

    #[test]
    fn feedback_archive_tree_drag_stages_implicit_folder_without_changing_directory() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tree.zip");
        let original = sample(&[
            ("sub/a.txt", b"a"),
            ("sub/nested/b.txt", b"b"),
            ("substring/sibling.txt", b"sibling"),
        ])?;
        fs::write(&path, &original)?;
        let mut s = open(&path);
        let id = s.e.tree.node_by_path("sub").unwrap().id;
        let mut pointer = Pointer::Idle;
        pointer.down(&s, Action::Folder(id), 50., 180.);
        let request = pointer.moving(&s, 75., 180., false).unwrap();
        assert!(matches!(&request,Request::DragDirectory(folder) if folder=="sub"));
        s.e.start(request);
        assert!(s.e.busy());
        assert!(s.filter.dir_path.is_empty());
        assert!(pointer.release(&s, Some(Action::Folder(id))).is_none());
        s.e.cancel();
        idle(&mut s);
        assert_eq!(fs::read(&path)?, original);
        let mut arch = Archive::open(&path, "auto")?;
        let cancel = AtomicBool::new(false);
        let (stage, staged) = arch.stage_drag_directory("sub", &cancel)?;
        let scratch = staged.parent().unwrap().to_owned();
        assert_eq!(staged.file_name().unwrap(), "sub");
        assert_eq!(fs::read(staged.join("a.txt"))?, b"a");
        assert_eq!(fs::read(staged.join("nested/b.txt"))?, b"b");
        assert_eq!(fs::read_dir(&scratch)?.count(), 1);
        assert!(!staged.join("sibling.txt").exists());
        drop(stage);
        assert!(!scratch.exists());
        for bad in ["", "missing", "../sub"] {
            assert!(arch.stage_drag_directory(bad, &cancel).is_err());
        }
        cancel.store(true, Ordering::Relaxed);
        assert!(arch.stage_drag_directory("sub", &cancel).is_err());
        assert_eq!(fs::read(&path)?, original);
        Ok(())
    }

    #[test]
    fn feedback_sidebar_right_click_exposes_checkable_panels() -> Result<()> {
        // Run the preference write in a separate process with a private LOCALAPPDATA.
        if std::env::var_os("PINEZIP_TEST_PANEL_CHILD").is_none() {
            let isolated = tempfile::tempdir()?;
            let status = std::process::Command::new(std::env::current_exe()?)
                .env("LOCALAPPDATA", isolated.path())
                .env("PINEZIP_TEST_PANEL_CHILD", "1")
                .args([
                    "--exact",
                    "interaction::tests::feedback_sidebar_right_click_exposes_checkable_panels",
                ])
                .status()?;
            assert!(status.success());
            assert!(
                isolated
                    .path()
                    .join("PineZip-Smooth-Experiment/prefs.json")
                    .exists()
            );
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sidebar.zip");
        fs::write(&path, sample(&[("sub/a.txt", b"one")])?)?;
        let mut s = open(&path);
        assert!(on_sidebar(&s, 48., 255.));
        assert!(!on_sidebar(&s, 800., 250.));
        let menu = panel_menu(&s)?;
        let checked =
            |m: &Menu, i: u32| unsafe { GetMenuState(m.0, i, MF_BYCOMMAND) & MF_CHECKED.0 != 0 };
        assert_eq!(unsafe { GetMenuItemCount(Some(menu.0)) }, 3);
        assert!(checked(&menu, 1));
        assert_eq!(checked(&menu, 2), s.prefs.show_recent_sidebar);
        assert!(!checked(&menu, 3));
        assert!(!s.prefs.show_inspector);
        assert_eq!(PANELS.map(|item| item.0), ["归档目录", "最近打开", "预览"]);
        s.act(PANELS[2].1, false, false);
        assert!(s.prefs.show_inspector);
        assert!(crate::prefs::UserPrefs::load().show_inspector);
        assert!(checked(&panel_menu(&s)?, 3));
        assert!(s.filter.dir_path.is_empty());
        Ok(())
    }

    fn paint(
        gfx: &std::rc::Rc<smooth_compose::Gfx>,
        s: &State,
    ) -> Result<(view::Spots, Vec<uia::Node>)> {
        let mut result = None;
        gfx.layer()?.paint(view::DESK.0, view::DESK.1, 1., |p| {
            result = Some(view::draw(p, s, 1.))
        })?;
        Ok(result.unwrap())
    }

    #[test]
    #[ignore = "Windows compositor"]
    fn feedback_settings_panel_geometry_is_stable_and_outside_dismisses() -> Result<()> {
        host::native_paint(|gfx| {
            let mut s = State::default();
            s.act(Action::Advanced(Page::Settings), false, false);
            let mut anchor = None;
            for label in ["外观", "压缩", "安全", "常规", "关于"] {
                let (spots, nodes) = paint(gfx, &s)?;
                let position = nodes.iter().find(|n| n.name == "关于").unwrap().rect;
                assert_eq!(position, *anchor.get_or_insert(position));
                let i = nodes
                    .iter()
                    .find(|n| n.name == label)
                    .unwrap()
                    .index
                    .unwrap();
                assert!(!outside_settings(&s, spots[i].0.cx(), spots[i].0.cy()));
                s.act(spots[i].1, false, false);
                assert_eq!(s.page, Page::Settings);
                assert_eq!(s.fields()[0].1, label);
            }
            assert!(outside_settings(&s, 10., 100.));
            s.act(Action::Back, false, false);
            assert_ne!(s.page, Page::Settings);
            Ok(())
        })
    }
    #[test]
    #[ignore = "Windows compositor"]
    fn feedback_settings_title_and_close_hit_target_are_aligned() -> Result<()> {
        host::native_paint(|gfx| {
            let mut s = State::default();
            s.act(Action::Advanced(Page::Settings), false, false);
            let (spots, nodes) = paint(gfx, &s)?;
            let title = nodes
                .iter()
                .find(|n| n.name == "设置" && n.index.is_none())
                .unwrap()
                .rect;
            let close = nodes.iter().find(|n| n.name == "关闭设置").unwrap();
            let r = spots[close.index.unwrap()].0;
            assert!(((title.bottom + title.top) as f32 / 2. - r.cy()).abs() <= 3.);
            assert!(r.cx() > 900. && r.w >= 40.);
            let edge = (r.cx() + 14., r.cy());
            let (_, action) = spots
                .iter()
                .find(|(rect, _)| rect.contains(edge.0, edge.1))
                .unwrap();
            assert_eq!(*action, Action::Back);
            s.act(*action, false, false);
            assert_ne!(s.page, Page::Settings);
            Ok(())
        })
    }
}
