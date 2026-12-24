use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::thread;

use jiff::{SignedDuration, Timestamp};
use machine::kube::credential;

fn mint(directory: &Path, valid_for: SignedDuration) -> Vec<String> {
    let script = format!(
        r#"echo minted >> {}/mints; sleep 0.2; echo '{{"status":{{"expirationTimestamp":"{}","token":"'$$'"}}}}'"#,
        directory.display(),
        Timestamp::now() + valid_for
    );
    ["sh", "-c", &script].map(str::to_owned).to_vec()
}

fn mints(directory: &Path) -> usize {
    fs::read_to_string(directory.join("mints")).unwrap().lines().count()
}

fn staging() -> Vec<(String, String)> {
    vec![("AWS_PROFILE".to_owned(), "staging".to_owned())]
}

#[test]
fn agents_asking_at_once_share_one_valid_credential() {
    let directory = tempfile::tempdir().unwrap();
    let command = mint(directory.path(), SignedDuration::from_mins(14));
    let ask = || credential(&command, &staging(), &directory.path().join("kept")).unwrap();

    let answers: Vec<String> = thread::scope(|scope| {
        let agents: Vec<_> = (0..12).map(|_| scope.spawn(ask)).collect();
        agents.into_iter().map(|agent| agent.join().unwrap()).collect()
    });

    assert_eq!(mints(directory.path()), 1);
    assert!(answers.iter().all(|answer| *answer == ask()));
}

#[test]
fn a_credential_about_to_expire_is_minted_again() {
    let directory = tempfile::tempdir().unwrap();
    let command = mint(directory.path(), SignedDuration::from_secs(30));
    let kept = directory.path().join("kept");

    assert_ne!(
        credential(&command, &staging(), &kept).unwrap(),
        credential(&command, &staging(), &kept).unwrap()
    );
    assert_eq!(mints(directory.path()), 2);
}

#[test]
fn accounts_never_share_a_credential() {
    let directory = tempfile::tempdir().unwrap();
    let command = mint(directory.path(), SignedDuration::from_mins(14));
    let kept = directory.path().join("kept");
    let production = vec![("AWS_PROFILE".to_owned(), "production".to_owned())];

    assert_ne!(
        credential(&command, &staging(), &kept).unwrap(),
        credential(&command, &production, &kept).unwrap()
    );
}

#[test]
fn a_failed_login_is_reported_and_not_kept() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("logged-in");
    let script = format!(r#"test -e {} && echo '{{}}'"#, marker.display());
    let command = ["sh", "-c", &script].map(str::to_owned);
    let kept = directory.path().join("kept");

    assert!(credential(&command, &staging(), &kept).is_err());
    fs::write(marker, "").unwrap();
    assert_eq!(credential(&command, &staging(), &kept).unwrap(), "{}\n");
}

#[test]
fn only_the_owner_can_read_a_credential() {
    let directory = tempfile::tempdir().unwrap();
    let kept = directory.path().join("kept");
    credential(&mint(directory.path(), SignedDuration::from_mins(14)), &staging(), &kept).unwrap();

    let file = fs::read_dir(&kept).unwrap().next().unwrap().unwrap();
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
}
