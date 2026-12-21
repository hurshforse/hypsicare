//! A corpus of real-format authentication and account log lines (sudo, su, login/shadow-utils, sshd, PAM modules,
//! polkit, systemd-logind, cron, audit, the shadow-utils account tools). For every line: no planted account name
//! survives the default Redactor (patterns only, no context), and the diagnostic fields that make the line useful
//! (TTY, PAM `service:operation`, the sudo COMMAND, `USER=root`, polkit action ids) are preserved.
//!
//! Forms that are still not recognised are listed in `KNOWN_LIMITATIONS.md` (number 12).

use hypsicare_core::Redactor;

const BOB: &str = "bobbyplant";
const CAROL: &str = "carolplant";

/// `(line, planted account names, fragments that must stay readable)`
#[allow(clippy::type_complexity)]
fn corpus() -> Vec<(&'static str, Vec<&'static str>, Vec<&'static str>)> {
    vec![
        // ---- sudo ----
        (
            "   bobbyplant : TTY=pts/0 ; PWD=/srv/www ; USER=root ; COMMAND=/usr/bin/systemctl restart nginx",
            vec![BOB],
            vec!["TTY=pts/0", "PWD=/srv/www", "USER=root", "COMMAND=/usr/bin/systemctl restart nginx"],
        ),
        (
            "sudo[4242]:   bobbyplant : 3 incorrect password attempts ; TTY=pts/1 ; PWD=/srv ; USER=root ; COMMAND=/bin/ls",
            vec![BOB],
            vec!["3 incorrect password attempts", "TTY=pts/1", "USER=root", "COMMAND=/bin/ls"],
        ),
        (
            "   bobbyplant : command not allowed ; TTY=pts/1 ; PWD=/srv ; USER=root ; COMMAND=/bin/su",
            vec![BOB],
            vec!["command not allowed", "TTY=pts/1", "USER=root", "COMMAND=/bin/su"],
        ),
        (
            "   bobbyplant : user NOT in sudoers ; TTY=pts/1 ; PWD=/srv ; USER=root ; COMMAND=/bin/ls",
            vec![BOB],
            vec!["user NOT in sudoers", "TTY=pts/1", "USER=root"],
        ),
        (
            "   deploy : TTY=pts/0 ; PWD=/srv ; USER=root ; COMMAND=/usr/bin/sudo -u bobbyplant /bin/true",
            vec![],
            vec!["TTY=pts/0", "USER=root", "COMMAND=/usr/bin/sudo -u bobbyplant /bin/true"],
        ),
        (
            "sudo[1]: pam_unix(sudo:session): session opened for user root(uid=0) by bobbyplant(uid=1000)",
            vec![BOB],
            vec!["sudo:session", "for user root(uid=0)"],
        ),
        ("sudo[1]: pam_unix(sudo:session): session closed for user root", vec![], vec!["sudo:session", "user root"]),
        (
            "sudo[1]: pam_unix(sudo:auth): authentication failure; logname=bobbyplant uid=1000 euid=0 tty=/dev/pts/1 ruser=bobbyplant rhost=  user=bobbyplant",
            vec![BOB],
            vec!["sudo:auth", "authentication failure", "tty=/dev/pts/1", "uid=1000 euid=0"],
        ),
        (
            "sudo[1]: pam_unix(sudo:auth): auth could not identify password for [bobbyplant]",
            vec![BOB],
            vec!["sudo:auth", "auth could not identify password"],
        ),
        ("sudo[1]: pam_unix(sudo:auth): conversation failed", vec![], vec!["sudo:auth", "conversation failed"]),
        // ---- su ----
        ("su: (to root) bobbyplant on pts/3", vec![BOB], vec!["(to root)", "on pts/3"]),
        ("su[1234]: FAILED SU (to root) bobbyplant on pts/3", vec![BOB], vec!["FAILED SU (to root)", "on pts/3"]),
        (
            "su[1]: pam_unix(su:session): session opened for user root(uid=0) by bobbyplant(uid=1000)",
            vec![BOB],
            vec!["su:session", "for user root(uid=0)"],
        ),
        (
            "su[1]: pam_unix(su-l:session): session opened for user carolplant(uid=1001) by bobbyplant(uid=1000)",
            vec![BOB, CAROL],
            vec!["su-l:session"],
        ),
        ("su[1]: Successful su for root by bobbyplant", vec![BOB], vec!["Successful su for root"]),
        ("su[1]: FAILED su for root by bobbyplant", vec![BOB], vec!["FAILED su for root"]),
        ("su[1]: + /dev/pts/3 bobbyplant:root", vec![BOB], vec!["/dev/pts/3"]),
        ("su[1]: - pts/3 bobbyplant:carolplant", vec![BOB, CAROL], vec!["pts/3"]),
        // ---- login / shadow-utils ----
        (
            "login[512]: FAILED LOGIN 1 FROM tty2 FOR bobbyplant, Authentication failure",
            vec![BOB],
            vec!["FAILED LOGIN 1 FROM tty2", "Authentication failure"],
        ),
        (
            "login[512]: FAILED LOGIN (1) on '/dev/tty2' FOR 'bobbyplant', Authentication failure",
            vec![BOB],
            vec!["FAILED LOGIN (1) on '/dev/tty2'", "Authentication failure"],
        ),
        (
            "login[512]: FAILED LOGIN (2) from 'console.example' FOR 'bobbyplant', Authentication failure",
            vec![BOB],
            vec!["FAILED LOGIN (2)", "Authentication failure"],
        ),
        (
            "login[512]: TOO MANY LOGIN TRIES (3) on '/dev/tty2' FOR 'bobbyplant'",
            vec![BOB],
            vec!["TOO MANY LOGIN TRIES (3) on '/dev/tty2'"],
        ),
        ("login[512]: FAILED LOGIN SESSION FROM tty2 FOR bobbyplant, Authentication failure", vec![BOB], vec!["tty2"]),
        ("login[512]: LOGIN ON tty2 BY bobbyplant", vec![BOB], vec!["LOGIN ON tty2"]),
        ("login[512]: ROOT LOGIN ON tty1", vec![], vec!["ROOT LOGIN ON tty1"]),
        (
            "login[512]: pam_unix(login:session): session opened for user bobbyplant(uid=1000) by LOGIN(uid=0)",
            vec![BOB],
            vec!["login:session", "by LOGIN(uid=0)"],
        ),
        ("login[512]: pam_unix(login:session): session closed for user bobbyplant", vec![BOB], vec!["login:session"]),
        // ---- systemd-logind ----
        ("systemd-logind[1]: New session 3 of user bobbyplant.", vec![BOB], vec!["New session 3 of user"]),
        (
            "systemd-logind[1]: Session 3 logged out. Waiting for processes to exit.",
            vec![],
            vec!["Session 3 logged out"],
        ),
        ("systemd-logind[1]: Removed session 3.", vec![], vec!["Removed session 3"]),
        ("systemd-logind[1]: New seat seat0.", vec![], vec!["New seat seat0"]),
        ("systemd[1]: Created slice User Slice of UID 1000.", vec![], vec!["UID 1000"]),
        (
            "systemd[1234]: pam_unix(systemd-user:session): session opened for user bobbyplant(uid=1000) by (uid=0)",
            vec![BOB],
            vec!["systemd-user:session"],
        ),
        // ---- sshd ----
        (
            "sshd[10]: Accepted publickey for bobbyplant from 203.0.113.9 port 51022 ssh2: ED25519 SHA256:abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG",
            vec![BOB, "203.0.113.9"],
            vec!["Accepted publickey", "port 51022 ssh2"],
        ),
        (
            "sshd[10]: Failed password for invalid user bobbyplant from 203.0.113.9 port 51022 ssh2",
            vec![BOB, "203.0.113.9"],
            vec!["Failed password", "port 51022 ssh2"],
        ),
        (
            "sshd[10]: Invalid user bobbyplant from 203.0.113.9 port 51022",
            vec![BOB, "203.0.113.9"],
            vec!["Invalid user", "port 51022"],
        ),
        (
            "sshd[10]: pam_unix(sshd:auth): authentication failure; logname= uid=0 euid=0 tty=ssh ruser= rhost=203.0.113.9  user=bobbyplant",
            vec![BOB, "203.0.113.9"],
            vec!["sshd:auth", "tty=ssh"],
        ),
        (
            "sshd[10]: Connection closed by authenticating user bobbyplant 203.0.113.9 port 51022 [preauth]",
            vec![BOB],
            vec!["Connection closed by authenticating user", "port 51022 [preauth]"],
        ),
        (
            "sshd[10]: Disconnected from user bobbyplant 203.0.113.9 port 51022",
            vec![BOB],
            vec!["Disconnected from user", "port 51022"],
        ),
        (
            "sshd[10]: Disconnecting authenticating user bobbyplant 203.0.113.9 port 51022: Too many authentication failures [preauth]",
            vec![BOB],
            vec!["Disconnecting authenticating user", "Too many authentication failures"],
        ),
        (
            "sshd[10]: pam_unix(sshd:session): session opened for user bobbyplant(uid=1000) by (uid=0)",
            vec![BOB],
            vec!["sshd:session"],
        ),
        (
            "sshd[10]: error: PAM: Authentication failure for bobbyplant from 203.0.113.9",
            vec![BOB],
            vec!["error: PAM: Authentication failure"],
        ),
        (
            "sshd[10]: Postponed keyboard-interactive for bobbyplant from 203.0.113.9 port 22 ssh2 [preauth]",
            vec![BOB],
            vec!["Postponed keyboard-interactive", "port 22 ssh2 [preauth]"],
        ),
        (
            "sshd[10]: User bobbyplant from 203.0.113.9 not allowed because not listed in AllowUsers",
            vec![BOB],
            vec!["not allowed because not listed in AllowUsers"],
        ),
        // ---- other PAM modules ----
        (
            "unix_chkpwd[7]: password check failed for user (bobbyplant)",
            vec![BOB],
            vec!["password check failed for user"],
        ),
        (
            "sshd[10]: pam_faillock(sshd:auth): Consecutive login failures for user bobbyplant account temporarily locked",
            vec![BOB],
            vec!["sshd:auth", "Consecutive login failures"],
        ),
        (
            "sshd[10]: pam_tally2(sshd:auth): user bobbyplant (1000) tally 5, deny 3",
            vec![BOB],
            vec!["sshd:auth", "tally 5, deny 3"],
        ),
        (
            "passwd[1]: pam_unix(passwd:chauthtok): password changed for bobbyplant",
            vec![BOB],
            vec!["passwd:chauthtok", "password changed for"],
        ),
        (
            "gdm-password][1234]: pam_unix(gdm-password:session): session opened for user bobbyplant(uid=1000) by (uid=0)",
            vec![BOB],
            vec!["gdm-password:session"],
        ),
        ("gdm-password][1234]: gkr-pam: unlocked login keyring", vec![], vec!["gkr-pam: unlocked login keyring"]),
        (
            "lightdm: pam_unix(lightdm:session): session opened for user bobbyplant(uid=1000) by (uid=0)",
            vec![BOB],
            vec!["lightdm:session"],
        ),
        // ---- polkit ----
        (
            "polkitd[800]: Registered Authentication Agent for unix-session:3 (system bus name :1.45 [/usr/bin/gnome-shell], object path /org/freedesktop/PolicyKit1/AuthenticationAgent, locale en_US.UTF-8)",
            vec![],
            vec!["unix-session:3", "/usr/bin/gnome-shell"],
        ),
        (
            "polkitd[800]: Operator of unix-session:3 successfully authenticated as unix-user:bobbyplant to gain TEMPORARY authorization for action org.freedesktop.systemd1.manage-units for system-bus-name::1.200 [systemctl restart x] (owned by unix-user:carolplant)",
            vec![BOB, CAROL],
            vec!["org.freedesktop.systemd1.manage-units", "unix-session:3", "[systemctl restart x]"],
        ),
        (
            "polkitd(authority=local): Operator of unix-session:c2 FAILED to authenticate to gain authorization for action org.freedesktop.udisks2.filesystem-mount for unix-process:1:2 [x] (owned by unix-user:bobbyplant)",
            vec![BOB],
            vec!["org.freedesktop.udisks2.filesystem-mount", "unix-process:1:2"],
        ),
        // ---- cron ----
        (
            "CRON[999]: pam_unix(cron:session): session opened for user bobbyplant(uid=1000) by (uid=0)",
            vec![BOB],
            vec!["cron:session"],
        ),
        ("cron[1]: (bobbyplant) CMD (/usr/bin/backup.sh --daily)", vec![BOB], vec!["CMD (/usr/bin/backup.sh --daily)"]),
        ("crond[1]: (bobbyplant) RELOAD (/var/spool/cron/bobbyplant)", vec![BOB], vec!["RELOAD"]),
        ("CROND[1]: (bobbyplant) CMDOUT (some output)", vec![BOB], vec!["CMDOUT (some output)"]),
        ("cron[1]: (root) CMD (run-parts /etc/cron.hourly)", vec![], vec!["(root) CMD (run-parts /etc/cron.hourly)"]),
        // ---- audit ----
        (
            r#"audit[1]: USER_AUTH pid=1 uid=0 auid=1000 ses=3 msg='op=PAM:authentication grantors=pam_unix acct="bobbyplant" exe="/usr/bin/sudo" hostname=? addr=? terminal=/dev/pts/1 res=success'"#,
            vec![BOB],
            vec!["op=PAM:authentication", "exe=\"/usr/bin/sudo\"", "terminal=/dev/pts/1", "res=success"],
        ),
        (
            r#"audit[1]: USER_START pid=1 uid=0 auid=1000 ses=3 msg='op=PAM:session_open grantors=pam_systemd,pam_unix acct="root" exe="/usr/bin/sudo" res=success'"#,
            vec![],
            vec!["acct=\"root\"", "op=PAM:session_open", "res=success"],
        ),
        (
            "audit[1]: USER_ACCT pid=1 uid=0 auid=1000 ses=3 msg='op=PAM:accounting acct=bobbyplant exe=/usr/sbin/sshd res=success'",
            vec![BOB],
            vec!["op=PAM:accounting", "exe=/usr/sbin/sshd", "res=success"],
        ),
        // ---- account tools ----
        (
            "useradd[1]: new user: name=bobbyplant, UID=1001, GID=1001, home=/home/bobbyplant, shell=/bin/bash, from=/dev/pts/0",
            vec![BOB],
            vec!["UID=1001, GID=1001", "shell=/bin/bash", "from=/dev/pts/0"],
        ),
        ("useradd[1]: new group: name=bobbyplant, GID=1001", vec![BOB], vec!["GID=1001"]),
        (
            "groupadd[1]: group added to /etc/group: name=bobbyplant, GID=1001",
            vec![BOB],
            vec!["group added to /etc/group"],
        ),
        ("usermod[1]: change user 'bobbyplant' password", vec![BOB], vec!["change user", "password"]),
        ("chage[1]: changed password expiry for bobbyplant", vec![BOB], vec!["changed password expiry for"]),
        ("userdel[1]: delete user 'bobbyplant'", vec![BOB], vec!["delete user"]),
        (
            "dovecot: imap-login: Login: user=<bobbyplant>, method=PLAIN, rip=203.0.113.9",
            vec![BOB, "203.0.113.9"],
            vec!["imap-login: Login:", "method=PLAIN"],
        ),
        (
            "pkexec[1]: bobbyplant: Executing command [USER=root] [TTY=unknown] [CWD=/srv] [COMMAND=/usr/bin/x]",
            vec![BOB],
            vec!["Executing command", "USER=root", "TTY=unknown", "COMMAND=/usr/bin/x"],
        ),
        (
            "groupmod[1]: group changed in /etc/group: name=bobbyplant, new name=carolplant",
            vec![BOB, CAROL],
            vec!["group changed in /etc/group"],
        ),
        // ---- Notice-level and common account forms of other daemons ----
        (
            "accounts-daemon[812]: change real name of user 'bobbyplant' (1000) to 'Bobby Plantson'",
            vec![BOB, "Plantson", "Bobby"],
            vec!["change real name of user", "(1000)"],
        ),
        ("accounts-daemon[812]: create user 'bobbyplant'", vec![BOB], vec!["create user"]),
        ("accounts-daemon[812]: delete user 'bobbyplant' (1000)", vec![BOB], vec!["delete user"]),
        (
            "accounts-daemon[812]: change email of user 'bobbyplant' (1000) to 'bob@plant.example'",
            vec![BOB, "plant.example"],
            vec!["change email of user"],
        ),
        (
            "accounts-daemon[812]: enable automatic login for user 'bobbyplant' (1000)",
            vec![BOB],
            vec!["automatic login for user", "(1000)"],
        ),
        (
            "accounts-daemon[812]: set password hint of user 'bobbyplant' (1000)",
            vec![BOB],
            vec!["set password hint of"],
        ),
        ("accounts-daemon[812]: set password and hint of user 'bobbyplant'", vec![BOB], vec!["set password and hint"]),
        ("accounts-daemon[812]: lock account of user 'bobbyplant'", vec![BOB], vec!["lock account of user"]),
        (
            "accounts-daemon[812]: set password expiration policy of user 'bobbyplant'",
            vec![BOB],
            vec!["expiration policy"],
        ),
        ("accounts-daemon[812]: uncache user 'bobbyplant'", vec![BOB], vec!["uncache user"]),
        (
            "accounts-daemon[812]: user 'bobbyplant' requested previously but not present on system",
            vec![BOB],
            vec!["requested previously but not present"],
        ),
        (
            "proftpd[91]: 203.0.113.9 (203.0.113.9[203.0.113.9]) - USER bobbyplant (Login failed): Incorrect password",
            vec![BOB, "203.0.113.9"],
            vec!["Incorrect password"],
        ),
        ("doas[77]: failed auth for bobbyplant", vec![BOB], vec!["failed auth for"]),
        (
            "doas[77]: command not permitted for bobbyplant: ls -l /root",
            vec![BOB],
            vec!["command not permitted for", "ls -l /root"],
        ),
        ("doas[77]: bobbyplant ran command ls as root from /srv", vec![BOB], vec!["ran command ls as root"]),
        (
            "proftpd[91]: 203.0.113.9 (203.0.113.9[203.0.113.9]) - USER bobbyplant: Login successful.",
            vec![BOB, "203.0.113.9"],
            vec!["Login successful"],
        ),
        ("gpasswd[5]: user bobbyplant added by root to group wheel", vec![BOB], vec!["added by root to group wheel"]),
        (
            "postfix/smtpd[9]: 3A1B2C: client=x, sasl_method=PLAIN, sasl_username=bobbyplant",
            vec![BOB],
            vec!["sasl_method=PLAIN"],
        ),
        (
            "audit[1]: USER_AUTH pid=7 uid=0 auid=1000 AUID=\"bobbyplant\" UID=\"root\" msg='op=PAM:authentication'",
            vec![BOB],
            vec!["UID=\"root\"", "op=PAM:authentication"],
        ),
        ("passwd[3]: password for 'bobbyplant' changed by 'root'", vec![BOB], vec!["changed by 'root'"]),
        ("userdel[3]: removed group 'bobbyplant' owned by 'bobbyplant'", vec![BOB], vec!["removed group", "owned by"]),
        (
            "newgrp[3]: user 'bobbyplant' (login 'bobbyplant' on pts/0) switched to group 'wheel'",
            vec![BOB],
            vec!["switched to group 'wheel'", "pts/0"],
        ),
        ("systemd-homed[1]: Home bobbyplant is now active.", vec![BOB], vec!["is now active"]),
        ("cupsd[1]: Queued on \"Laser\" by \"bobbyplant\".", vec![BOB], vec!["Queued on \"Laser\""]),
        (
            "sshd[11]: Starting session: shell on pts/0 for bobbyplant from 203.0.113.9 port 4000 id 0",
            vec![BOB, "203.0.113.9"],
            vec!["Starting session: shell on pts/0"],
        ),
    ]
}

#[test]
fn no_planted_account_survives_and_the_diagnostic_fields_stay() {
    let c = corpus();
    assert!(c.len() >= 40, "{} lines", c.len());
    let mut failures = Vec::new();
    for (line, planted, keep) in &c {
        let red = Redactor::new();
        let o = red.redact(line).into_owned();
        for p in planted {
            if o.contains(p) {
                failures.push(format!("{p} survived\n   in:  {line}\n   out: {o}"));
            }
        }
        for k in keep {
            if !o.contains(k) {
                failures.push(format!("`{k}` was lost\n   in:  {line}\n   out: {o}"));
            }
        }
    }
    assert!(failures.is_empty(), "{} problem(s):\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn one_account_is_one_placeholder_across_the_corpus() {
    let red = Redactor::new();
    let a = red.redact("login[512]: FAILED LOGIN (1) on '/dev/tty2' FOR 'bobbyplant', Authentication failure");
    let b = red.redact("systemd-logind[1]: New session 3 of user bobbyplant.");
    let ph = |s: &str| s.split("<user-").nth(1).and_then(|t| t.split('>').next()).map(str::to_string);
    assert!(ph(&a).is_some() && ph(&a) == ph(&b), "{a} / {b}");
}
