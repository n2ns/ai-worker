use super::*;
use std::fs;

/// A directory that is deleted at the end.
struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("nexus-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn write(&self, file: &str, content: impl AsRef<[u8]>) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn skill(&self, folder: &str, name: &str, description: &str) {
        let text = format!("---\nname: {name}\ndescription: {description}\n---\nHow to {name}\n");
        self.write(&format!("{folder}/{MAIN}"), text);
    }

    fn skills(&self, folders: &[&str]) -> Skills {
        Skills::new(folders.iter().map(|folder| self.0.join(folder)).collect())
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Link to a folder, in the way that needs no special rights.
fn link(to: &Path, at: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(to, at).unwrap();
    #[cfg(windows)]
    {
        // It takes what follows a slash for an option.
        let [at, to] = [at, to].map(|path| path.to_str().unwrap().replace('/', "\\"));
        let mut command = std::process::Command::new("cmd");
        let made = command
            .args(["/c", "mklink", "/J", &at, &to])
            .output()
            .unwrap();
        assert!(made.status.success());
    }
}

/// Wait until these are the skills, by name and description.
fn expect(skills: &Skills, expected: &[(&str, &str)]) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let all = skills.all();
        let found: Vec<_> = all
            .iter()
            .map(|s| (s.name.as_str(), s.description.as_str()))
            .collect();
        if found == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{found:?} instead of {expected:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn read(skills: &Skills, arguments: Value) -> Result<String, String> {
    let read = skills.call("", TOOL, &arguments, &Cancel::default());
    read.map(|output| output.text)
        .map_err(|error| error.to_string())
}

#[test]
fn the_earlier_folder_counts_and_broken_skills_do_not() {
    let directory = Directory::new("skills-found");
    directory.skill("ours/cook", "cook", "ours");
    directory.skill("theirs/cook", "cook", "theirs");
    directory.skill("theirs/a", "wash", "theirs too");
    directory.write("theirs/unnamed/SKILL.md", "Just a text");
    directory.write("theirs/broken/SKILL.md", "---\nname: broken");
    directory.write("theirs/no skill/README.md", "");
    directory.write("theirs/file", "");
    let skills = directory.skills(&["missing", "ours", "theirs"]);
    let expected = [
        ("cook", "ours"),
        ("unnamed", "Just a text"),
        ("wash", "theirs too"),
    ];
    expect(&skills, &expected);
    let state = skills.0.state.lock().unwrap();
    let broken: Vec<_> = state.found.broken.keys().collect();
    assert_eq!(broken, [&directory.0.join("theirs/broken")]);
}

#[test]
fn offers_only_what_is_on() {
    assert_eq!(Skills::default().tools(), []);
    let directory = Directory::new("skills-off");
    directory.skill("cook", "cook", "for the hungry");
    directory.skill("wash", "wash", "for the dirty");
    let skills = directory.skills(&["."]);
    expect(
        &skills,
        &[("cook", "for the hungry"), ("wash", "for the dirty")],
    );
    skills.clone().turn_off(BTreeSet::from(["wash".into()]));
    let enabled: Vec<_> = skills.all().iter().map(|skill| skill.enabled).collect();
    assert_eq!(enabled, [true, false]);

    let tools = skills.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "read_skill");
    assert!(
        tools[0].description.ends_with("\n- cook：for the hungry"),
        "{tools:?}"
    );
    assert!(
        read(&skills, json!({ "name": "cook" }))
            .unwrap()
            .ends_with("How to cook\n")
    );
    assert!(read(&skills, json!({ "name": "wash" })).is_err());
    assert!(
        skills
            .call("", "wash", &json!({ "name": "cook" }), &Cancel::default())
            .is_err()
    );

    skills.turn_off(BTreeSet::from(["cook".into(), "wash".into()]));
    assert_eq!(skills.tools(), []);
}

#[test]
fn keeps_from_the_model_what_only_the_user_may_start() {
    let directory = Directory::new("skills-user");
    let text = "---\nname: deploy\ndescription: ours\ndisable-model-invocation: true\n---\n";
    directory.write("ours/deploy/SKILL.md", text);
    directory.skill("theirs/deploy", "deploy", "theirs");
    directory.skill("theirs/cook", "cook", "for the hungry");
    let skills = directory.skills(&["ours", "theirs"]);
    expect(&skills, &[("cook", "for the hungry")]);
    assert!(!skills.tools()[0].description.contains("deploy"));
    assert!(read(&skills, json!({ "name": "deploy" })).is_err());
}

#[test]
fn looks_again_before_reading() {
    let directory = Directory::new("skills-again");
    directory.write("cook/more.md", "More");
    let user = "---\nname: cook\ndescription: x\ndisable-model-invocation: true\n---\nSecret";
    let renamed = "---\nname: wash\ndescription: x\n---\n";
    for text in [user, renamed, "---\nname: cook"] {
        directory.skill("cook", "cook", "for the hungry");
        let skills = directory.skills(&["."]);
        expect(&skills, &[("cook", "for the hungry")]);
        // As if the change came right after the last look.
        skills.0.state.lock().unwrap().last = Some(Instant::now() + Duration::from_secs(60));
        assert!(read(&skills, json!({ "name": "cook", "file": "more.md" })).is_ok());
        directory.write("cook/SKILL.md", text);
        for file in ["", "more.md", "./SKILL.md"] {
            let read = read(&skills, json!({ "name": "cook", "file": file }));
            assert!(read.is_err(), "{file}: {read:?}");
        }
    }
}

#[test]
fn tells_where_the_folder_of_the_skill_is() {
    let directory = Directory::new("skills-where");
    directory.skill("cook", "cook", "for the hungry");
    directory.write("cook/more.md", "More");
    let skills = Skills::new(vec![directory.0.clone()]);
    expect(&skills, &[("cook", "for the hungry")]);
    let main = read(&skills, json!({ "name": "cook" })).unwrap();
    // The temporary directory can have a double slash in its path.
    let folder = std::path::absolute(directory.0.join("cook")).unwrap();
    let start = format!("技能文件夹：{}\n\n---\nname: cook\n", folder.display());
    assert!(main.starts_with(&start), "{main}");
    let more = read(&skills, json!({ "name": "cook", "file": "more.md" }));
    assert_eq!(more.as_deref(), Ok("More"));
}

#[test]
fn sees_changes_while_running() {
    let directory = Directory::new("skills-changes");
    let skills = directory.skills(&["."]);
    expect(&skills, &[]);
    directory.skill("cook", "cook", "old");
    expect(&skills, &[("cook", "old")]);
    directory.skill("cook", "cook", "new");
    expect(&skills, &[("cook", "new")]);
    fs::remove_dir_all(directory.0.join("cook")).unwrap();
    expect(&skills, &[]);
}

#[test]
fn does_not_wait_for_a_slow_disk() {
    let directory = Directory::new("skills-slow");
    directory.skill("cook", "cook", "old");
    let skills = directory.skills(&["."]);
    expect(&skills, &[("cook", "old")]);
    // As if a thread were still looking.
    skills.0.state.lock().unwrap().looking = true;
    let begin = Instant::now();
    assert_eq!(skills.tools().len(), 1);
    assert!(begin.elapsed() < Duration::from_secs(1));
    // The window does not even wait for the usual time.
    let begin = Instant::now();
    assert_eq!(skills.known().len(), 1);
    assert!(begin.elapsed() < PATIENCE);
}

#[test]
fn the_window_gets_what_is_new_a_little_later() {
    let directory = Directory::new("skills-known");
    directory.skill("cook", "cook", "old");
    let skills = directory.skills(&["."]);
    expect(&skills, &[("cook", "old")]);
    directory.skill("wash", "wash", "new");
    let deadline = Instant::now() + Duration::from_secs(20);
    while skills.known().len() < 2 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn reads_only_the_folder_of_the_skill() {
    let directory = Directory::new("skills-files");
    directory.skill("real/cook", "cook", "for the hungry");
    directory.write("real/cook/more/soup.md", "Soup");
    directory.write("real/secret/key.md", "secret");
    fs::create_dir(directory.0.join("skills")).unwrap();
    // Neither the link to the skill nor one within it is a problem, but one out of it is.
    let cook = directory.0.join("real/cook");
    link(&cook, &directory.0.join("skills/cook"));
    link(&cook.join("more"), &cook.join("inside"));
    link(&directory.0.join("real/secret"), &cook.join("outside"));
    let skills = directory.skills(&["skills"]);
    expect(&skills, &[("cook", "for the hungry")]);

    let file = |file: &str| read(&skills, json!({ "name": "cook", "file": file }));
    for path in ["more/soup.md", "./more/soup.md", "inside/soup.md"] {
        assert_eq!(file(path).as_deref(), Ok("Soup"), "{path}");
    }
    assert_eq!(file(""), read(&skills, json!({ "name": "cook" })));
    let outside = file::Problem::Outside.to_string();
    let absolute = directory.0.join("real/secret/key.md");
    let absolute = absolute.to_str().unwrap();
    for path in [
        "../secret/key.md",
        "more/../../secret/key.md",
        "outside/key.md",
        absolute,
    ] {
        assert_eq!(file(path), Err(outside.clone()), "{path}");
    }
    #[cfg(windows)]
    for path in [
        r"\\localhost\share\key.md",
        r"C:key.md",
        r"\key.md",
        r"..\secret\key.md",
    ] {
        assert_eq!(file(path), Err(outside.clone()), "{path}");
    }
    assert_eq!(file("more"), Err(file::Problem::NotAFile.to_string()));
    assert!(file("missing.md").is_err());
}

#[test]
fn cuts_long_files_and_refuses_binary_ones() {
    let directory = Directory::new("skills-long");
    directory.skill("cook", "cook", "for the hungry");
    // The limit falls within a character.
    directory.write("cook/long.md", format!("a{}", "字".repeat(file::LIMIT / 3)));
    directory.write("cook/fits.md", "a".repeat(file::LIMIT));
    directory.write("cook/image.png", b"\x89PNG\r\n\x1a\n");
    directory.write("cook/zero", b"text\0");
    directory.write("cook/half", &"字".as_bytes()[..2]);
    let skills = directory.skills(&["."]);
    expect(&skills, &[("cook", "for the hungry")]);
    let file = |file: &str| read(&skills, json!({ "name": "cook", "file": file }));
    let long = file("long.md").unwrap();
    let kept = format!("a{}\n\n", "字".repeat(file::LIMIT / 3 - 1));
    let expected = format!(
        "（文件太长，后面还有 3 字节没有给出，可用 offset={} 继续读）",
        file::LIMIT - 2
    );
    assert_eq!(long.strip_prefix(&kept), Some(expected.as_str()));
    assert_eq!(file("fits.md").unwrap().len(), file::LIMIT);
    for binary in ["image.png", "zero", "half"] {
        assert_eq!(
            file(binary),
            Err(file::Problem::NotText.to_string()),
            "{binary}"
        );
    }
}

#[test]
fn long_skill_can_be_read_in_chunks_under_worker_limit() {
    let directory = Directory::new("skills-chunks");
    directory.skill("cook", "cook", "for the hungry");
    let body = format!("{}TAIL_MARKER", "a".repeat(20_000));
    directory.write("cook/long.md", &body);
    let skills = directory.skills(&["."]);
    expect(&skills, &[("cook", "for the hungry")]);

    let first = read(&skills, json!({ "name": "cook", "file": "long.md" })).unwrap();
    assert!(
        first.chars().count() < 16_000,
        "first chunk must stay under built-in worker's 16000-char limit, got {}",
        first.chars().count()
    );
    assert!(
        first.contains("offset="),
        "truncated output should tell the model how to continue: {first}"
    );
    let second = read(
        &skills,
        json!({ "name": "cook", "file": "long.md", "offset": file::LIMIT }),
    )
    .unwrap();
    assert!(
        second.contains("TAIL_MARKER"),
        "second chunk should contain the tail of the file: {second}"
    );
}

/// Each thread that ends costs memory with some graphics drivers, see `Skills::look`.
#[test]
fn one_thread_looks_again_and_again_and_ends_with_the_skills() {
    let directory = Directory::new("skills-one-thread");
    directory.skill("cook", "cook", "for the hungry");
    let skills = directory.skills(&["."]);
    expect(&skills, &[("cook", "for the hungry")]);
    let looker = skills.0.state.lock().unwrap().looker.clone().unwrap();
    directory.skill("bake", "bake", "for the sweet tooth");
    expect(
        &skills,
        &[("bake", "for the sweet tooth"), ("cook", "for the hungry")],
    );
    // Each thread holds a weak one for as long as it runs.
    assert_eq!(Arc::weak_count(&skills.0), 1);

    drop(skills);
    let deadline = Instant::now() + Duration::from_secs(20);
    while looker.send(()).is_ok() {
        assert!(Instant::now() < deadline, "the thread goes on");
        thread::sleep(Duration::from_millis(10));
    }
}
