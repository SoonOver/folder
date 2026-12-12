use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Navigator {
    pub current: PathBuf,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
}

impl Navigator {
    pub fn new(start: PathBuf) -> Self {
        Self {
            current: start,
            back: Vec::new(),
            forward: Vec::new(),
        }
    }

    pub fn navigate_to(&mut self, target: PathBuf) {
        if target == self.current {
            return;
        }
        self.back.push(std::mem::replace(&mut self.current, target));
        self.forward.clear();
    }

    pub fn go_back(&mut self) -> bool {
        match self.back.pop() {
            Some(previous) => {
                self.forward
                    .push(std::mem::replace(&mut self.current, previous));
                true
            }
            None => false,
        }
    }

    pub fn go_forward(&mut self) -> bool {
        match self.forward.pop() {
            Some(next) => {
                self.back.push(std::mem::replace(&mut self.current, next));
                true
            }
            None => false,
        }
    }

    pub fn go_up(&mut self) -> bool {
        match self.current.parent() {
            Some(parent) => {
                let parent = parent.to_path_buf();
                self.navigate_to(parent);
                true
            }
            None => false,
        }
    }
}

pub fn bookmarks() -> Vec<(String, PathBuf)> {
    let user_dirs = directories::UserDirs::new();
    let home = user_dirs
        .as_ref()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/"));

    let pick = |dir: Option<&std::path::Path>, name: &str| -> PathBuf {
        dir.map(|path| path.to_path_buf())
            .unwrap_or_else(|| home.join(name))
    };

    let desktop = user_dirs.as_ref().and_then(|dirs| dirs.desktop_dir());
    let documents = user_dirs.as_ref().and_then(|dirs| dirs.document_dir());
    let downloads = user_dirs.as_ref().and_then(|dirs| dirs.download_dir());
    let pictures = user_dirs.as_ref().and_then(|dirs| dirs.picture_dir());
    let music = user_dirs.as_ref().and_then(|dirs| dirs.audio_dir());
    let videos = user_dirs.as_ref().and_then(|dirs| dirs.video_dir());

    vec![
        ("Home".to_string(), home.clone()),
        ("Desktop".to_string(), pick(desktop, "Desktop")),
        ("Documents".to_string(), pick(documents, "Documents")),
        ("Downloads".to_string(), pick(downloads, "Downloads")),
        ("Pictures".to_string(), pick(pictures, "Pictures")),
        ("Music".to_string(), pick(music, "Music")),
        ("Videos".to_string(), pick(videos, "Videos")),
        ("Root".to_string(), PathBuf::from("/")),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigate_back_forward_roundtrip() {
        let mut nav = Navigator::new(PathBuf::from("/a"));
        nav.navigate_to(PathBuf::from("/b"));
        nav.navigate_to(PathBuf::from("/c"));
        assert_eq!(nav.current, PathBuf::from("/c"));

        assert!(nav.go_back());
        assert_eq!(nav.current, PathBuf::from("/b"));
        assert!(nav.go_back());
        assert_eq!(nav.current, PathBuf::from("/a"));
        assert!(!nav.go_back());
        assert_eq!(nav.current, PathBuf::from("/a"));

        assert!(nav.go_forward());
        assert_eq!(nav.current, PathBuf::from("/b"));

        nav.navigate_to(PathBuf::from("/d"));
        assert_eq!(nav.current, PathBuf::from("/d"));
        assert!(!nav.go_forward());
        assert_eq!(nav.current, PathBuf::from("/d"));
        assert!(nav.go_back());
        assert_eq!(nav.current, PathBuf::from("/b"));
    }

    #[test]
    fn navigate_to_same_path_is_noop() {
        let mut nav = Navigator::new(PathBuf::from("/a"));
        nav.navigate_to(PathBuf::from("/a"));
        assert_eq!(nav.current, PathBuf::from("/a"));
        assert!(!nav.go_back());
        assert!(!nav.go_forward());

        nav.navigate_to(PathBuf::from("/b"));
        nav.navigate_to(PathBuf::from("/b"));
        assert!(nav.go_back());
        assert_eq!(nav.current, PathBuf::from("/a"));
        assert!(!nav.go_back());
    }

    #[test]
    fn go_up_at_root_is_false() {
        let mut nav = Navigator::new(PathBuf::from("/"));
        assert!(!nav.go_up());
        assert_eq!(nav.current, PathBuf::from("/"));
        assert!(!nav.go_back());

        let mut nav = Navigator::new(PathBuf::from("/a/b"));
        assert!(nav.go_up());
        assert_eq!(nav.current, PathBuf::from("/a"));
        assert!(nav.go_back());
        assert_eq!(nav.current, PathBuf::from("/a/b"));
    }

    #[test]
    fn bookmarks_start_with_home_and_end_with_root() {
        let marks = bookmarks();
        assert_eq!(marks.len(), 8);
        let labels: Vec<&str> = marks.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Home",
                "Desktop",
                "Documents",
                "Downloads",
                "Pictures",
                "Music",
                "Videos",
                "Root"
            ]
        );
        assert_eq!(marks[0].0, "Home");
        if let Some(home) = std::env::var_os("HOME") {
            assert!(marks[0].1.starts_with(&home));
        }
        assert_eq!(
            marks.last().unwrap(),
            &("Root".to_string(), PathBuf::from("/"))
        );
    }
}
