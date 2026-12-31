use anyhow::Result;
use pinezip::Archive;
use std::{path::PathBuf, sync::atomic::AtomicBool};
use windows_legacy::{
    Win32::{
        Foundation::HWND,
        System::{
            Com::IDataObject,
            Ole::{DROPEFFECT_COPY, OleInitialize, OleUninitialize},
        },
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
            Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName, SHDoDragDrop},
        },
    },
    core::HSTRING,
};

pub struct Staged {
    _dir: pinezip::export::Stage,
    pub(super) path: PathBuf,
}

pub fn prepare(z: &mut Archive, index: usize, cancel: &AtomicBool) -> Result<Staged> {
    let (dir, path) = z.stage_drag(index, cancel)?;
    Ok(staged(dir, path))
}

pub fn prepare_directory(z: &mut Archive, directory: &str, cancel: &AtomicBool) -> Result<Staged> {
    let (dir, path) = z.stage_drag_directory(directory, cancel)?;
    Ok(staged(dir, path))
}

fn staged(dir: pinezip::export::Stage, path: PathBuf) -> Staged {
    // Shell parsing names do not accept the extended DOS path returned by canonicalize.
    let path = match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if rest.starts_with("UNC\\") => PathBuf::from(format!(r"\\{}", &rest[4..])),
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    };
    Staged { _dir: dir, path }
}

// OLE initialization is per thread. Balance even S_FALSE from an existing STA.
struct Apartment;
impl Apartment {
    fn enter() -> Result<Self> {
        unsafe { OleInitialize(None)? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

impl Staged {
    fn data_object(&self, _sta: &Apartment) -> Result<IDataObject> {
        let path = HSTRING::from(self.path.as_os_str());
        unsafe {
            let item: IShellItem = SHCreateItemFromParsingName(&path, None)?;
            Ok(item.BindToHandler(None, &BHID_DataObject)?)
        }
    }

    pub fn drag(self) -> Result<&'static str> {
        let sta = Apartment::enter()?;
        let data = self.data_object(&sta)?;
        // Preparation is asynchronous. Never start a drag after button release.
        if unsafe { GetAsyncKeyState(VK_LBUTTON.0.into()) } >= 0 {
            return Ok("已取消拖出");
        }
        let effect = unsafe { SHDoDragDrop(HWND(0), &data, None, DROPEFFECT_COPY)? };
        Ok(if effect == DROPEFFECT_COPY {
            "已交给目标应用复制"
        } else {
            "已取消拖出"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pinezip::motw;
    use std::{fs, path::Path};
    use windows_legacy::Win32::{
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
            Ole::{CF_HDROP, ReleaseStgMedium},
        },
        UI::Shell::{DragQueryFileW, HDROP},
    };

    #[test]
    fn shell_receives_only_selected_file_and_zone() -> Result<()> {
        let root = tempfile::tempdir()?;
        let src = root.path().join("test.zip");
        fs::write(
            &src,
            crate::tests::sample(&[("a.txt", b"other"), ("sub/松 果.txt", b"selected")])?,
        )?;
        let zone = "[ZoneTransfer]\r\nZoneId=3\r\n";
        let marked = motw::write_zone(&src, zone)?;
        let mut z = Archive::open(&src, "auto")?;
        let file = prepare(&mut z, 1, &AtomicBool::new(false))?;
        let path = file.path.clone();
        assert_eq!(path.file_name().unwrap(), "松 果.txt");
        assert_eq!(fs::read(&path)?, b"selected");
        assert_eq!(motw::read_zone(&path)?.as_deref(), marked.then_some(zone));
        let sta = Apartment::enter()?;
        let data = file.data_object(&sta)?;
        let format = FORMATETC {
            cfFormat: CF_HDROP.0,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
            ..Default::default()
        };
        let mut name = [0u16; 1024];
        let (count, length) = unsafe {
            let mut medium = data.GetData(&format)?;
            let handle = HDROP(medium.u.hGlobal.0 as isize);
            let count = DragQueryFileW(handle, u32::MAX, None);
            let length = DragQueryFileW(handle, 0, Some(&mut name));
            ReleaseStgMedium(&mut medium);
            (count, length)
        };
        assert_eq!(count, 1);
        assert_eq!(
            Path::new(&String::from_utf16(&name[..length as usize])?),
            path
        );
        drop(data);
        drop(file);
        assert!(!path.parent().unwrap().try_exists()?);
        Ok(())
    }

    #[test]
    fn shell_folder_copies_from_temp_to_workspace() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dest = tempfile::tempdir_in(std::env::current_dir()?)?;
        let src = root.path().join("test.zip");
        fs::write(
            &src,
            crate::tests::sample(&[("sub/copy.txt", b"cross volume")])?,
        )?;
        let zone = "[ZoneTransfer]\r\nZoneId=3\r\n";
        let marked = motw::write_zone(&src, zone)?;
        let mut z = Archive::open(&src, "auto")?;
        let file = prepare(&mut z, 0, &AtomicBool::new(false))?;
        copy_to_folder(file, dest.path())?;
        let output = dest.path().join("copy.txt");
        assert_eq!(fs::read(&output)?, b"cross volume");
        assert_eq!(motw::read_zone(&output)?.as_deref(), marked.then_some(zone));
        Ok(())
    }

    #[test]
    fn shell_folder_copies_large_tree_and_zone() -> Result<()> {
        use std::io::Write;
        use zip::{ZipWriter, write::SimpleFileOptions};
        let root = tempfile::tempdir()?;
        let dest = tempfile::tempdir_in(std::env::current_dir()?)?;
        let src = root.path().join("tree.zip");
        let mut zip = ZipWriter::new(fs::File::create(&src)?);
        let opt = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zip.add_directory("data/", opt)?;
        let bytes: Vec<u8> = (0..10 * 1024 * 1024).map(|i| i as u8).collect();
        zip.start_file("data/large.bin", opt)?;
        zip.write_all(&bytes)?;
        zip.start_file("data/sub/sample.txt", opt)?;
        zip.write_all(b"PineZip B3")?;
        zip.start_file("data-other.txt", opt)?;
        zip.write_all(b"excluded")?;
        zip.finish()?;
        let zone = "[ZoneTransfer]\r\nZoneId=3\r\n";
        let marked = motw::write_zone(&src, zone)?;
        let mut z = Archive::open(&src, "auto")?;
        let tree = prepare(&mut z, 0, &AtomicBool::new(false))?;
        let cache = tree.path.parent().unwrap().to_owned();
        println!(
            "Shell transfer {:?} to {:?}, zone={marked}",
            cache,
            dest.path()
        );
        copy_to_folder(tree, dest.path())?;
        assert!(!cache.try_exists()?);
        assert_eq!(fs::read_dir(dest.path())?.count(), 1);
        let large = dest.path().join("data/large.bin");
        let small = dest.path().join("data/sub/sample.txt");
        assert_eq!(fs::read(&large)?, bytes);
        assert_eq!(fs::read(&small)?, b"PineZip B3");
        for path in [large, small] {
            assert_eq!(motw::read_zone(&path)?.as_deref(), marked.then_some(zone));
        }
        Ok(())
    }

    #[test]
    fn shell_copies_implicit_directory_and_nested_files_only() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dest = tempfile::tempdir_in(std::env::current_dir()?)?;
        let src = root.path().join("implicit.zip");
        fs::write(
            &src,
            crate::tests::sample(&[
                ("project/a.txt", b"a"),
                ("project/nested/b.txt", b"nested"),
                ("project-other/c.txt", b"excluded"),
            ])?,
        )?;
        let mut z = Archive::open(&src, "auto")?;
        let tree = prepare_directory(&mut z, "project", &AtomicBool::new(false))?;
        let cache = tree.path.parent().unwrap().to_owned();
        copy_to_folder(tree, dest.path())?;
        assert!(!cache.try_exists()?);
        assert_eq!(fs::read_dir(dest.path())?.count(), 1);
        assert_eq!(fs::read(dest.path().join("project/a.txt"))?, b"a");
        assert_eq!(
            fs::read(dest.path().join("project/nested/b.txt"))?,
            b"nested"
        );
        assert!(!dest.path().join("project-other").exists());
        Ok(())
    }

    fn copy_to_folder(file: Staged, dest: &Path) -> Result<()> {
        use windows_legacy::Win32::{
            Foundation::POINTL,
            System::{
                Ole::IDropTarget,
                SystemServices::{MK_CONTROL, MK_LBUTTON},
            },
            UI::Shell::BHID_SFUIObject,
        };
        let sta = Apartment::enter()?;
        let data = file.data_object(&sta)?;
        let mut effect = DROPEFFECT_COPY;
        unsafe {
            let folder: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(dest.as_os_str()), None)?;
            let target: IDropTarget = folder.BindToHandler(None, &BHID_SFUIObject)?;
            target.DragEnter(
                &data,
                MK_LBUTTON | MK_CONTROL,
                POINTL::default(),
                &mut effect,
            )?;
            assert_eq!(effect, DROPEFFECT_COPY);
            target.Drop(&data, MK_CONTROL, POINTL::default(), &mut effect)?;
        }
        drop(data);
        drop(file);
        Ok(())
    }
}
