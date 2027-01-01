//! Where settings come from, and that no password ever shows up in an error.

use postgres::{
    Environment, Error, Settings,
    settings::{Binding, Encryption, Logins, Mode, Origin, Place, Roots, TlsVersions, Wanted},
};
use std::{ffi::OsString, fs, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

/// A home that's removed again.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Home {
        let path = std::env::temp_dir().join(format!("postgres-settings-{name}-{}", std::process::id()));
        _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("sockets")).unwrap();
        Home(path)
    }

    fn write(&self, name: &str, content: &str, mode: u32) {
        fs::write(self.0.join(name), content).unwrap();
        fs::set_permissions(self.0.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }

    fn with(&self, variables: &[(&str, &str)]) -> Environment {
        Environment {
            variables: variables.iter().map(|(name, value)| (name.to_string(), OsString::from(value))).collect(),
            home: Some(self.0.clone()),
            user: Some("me".into()),
            sockets: vec![self.0.join("sockets"), self.0.join("others")],
            shared: vec![self.0.join("shared")],
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(&self.0);
    }
}

fn host(name: &str, port: u16) -> Place {
    Place::Network { name: name.into(), address: None, port }
}

fn password(settings: &Settings, host: usize) -> Option<(Vec<u8>, Origin)> {
    let password = settings.hosts[host].password.clone()?;
    // Nobody can see it, but it can be compared.
    let is = |text: &[u8]| postgres::Secret::new(text) == password.secret;
    let known: [&[u8]; 8] = [b"secret", b"p@ss:w/rd?", b"pa:ss\\w", b"from file", b"for any", b"from variable", b"from service", b"*"];
    Some((known.into_iter().find(|text| is(text)).expect("it's one of these").to_vec(), password.from))
}

#[test]
fn urls() {
    let home = Home::new("urls");
    let environment = home.with(&[]);
    let settings = |url: &str| Settings::new(url, "test", &environment).unwrap_or_else(|error| panic!("{url}: {error}"));
    let places = |url: &str| settings(url).hosts.into_iter().map(|host| host.place).collect::<Vec<_>>();
    for (url, expected) in [
        ("postgres://db.example.com", vec![host("db.example.com", 5432)]),
        ("postgresql://db:5433/shop", vec![host("db", 5433)]),
        ("postgres://a:1,b,c:3/x", vec![host("a", 1), host("b", 5432), host("c", 3)]),
        ("postgres://[::1]:5433/x", vec![host("::1", 5433)]),
        ("postgres://[2001:db8::1],b:7", vec![host("2001:db8::1", 5432), host("b", 7)]),
        ("postgres://a,b?port=9", vec![host("a", 9), host("b", 9)]),
        ("postgres://ignored?host=x&port=8", vec![host("x", 8)]),
        ("postgres://?host=x&hostaddr=10.0.0.1", vec![Place::Network { name: "x".into(), address: Some([10, 0, 0, 1].into()), port: 5432 }]),
        ("postgres://?hostaddr=10.0.0.1,::1&port=1,2", vec![Place::Network { name: "10.0.0.1".into(), address: Some([10, 0, 0, 1].into()), port: 1 }, Place::Network { name: "::1".into(), address: Some("::1".parse().unwrap()), port: 2 }]),
        ("postgres://%2Fvar%2Flib%2Fpg:5433/x", vec![Place::Socket("/var/lib/pg/.s.PGSQL.5433".into())]),
        ("postgres:///x?host=/var/lib/pg", vec![Place::Socket("/var/lib/pg/.s.PGSQL.5432".into())]),
        ("postgres://", vec![Place::Socket(home.0.join("sockets/.s.PGSQL.5432"))]),
        ("postgres://:5433", vec![Place::Socket(home.0.join("sockets/.s.PGSQL.5433"))]),
    ] {
        assert_eq!(places(url), expected, "{url}");
    }
    // Of several usual folders, it's the one with a socket.
    fs::create_dir_all(home.0.join("others")).unwrap();
    fs::write(home.0.join("others/.s.PGSQL.5432"), "").unwrap();
    assert_eq!(places("postgres:///x"), [Place::Socket(home.0.join("others/.s.PGSQL.5432"))]);

    let names = |url: &str| { let settings = settings(url); (settings.user, settings.database) };
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
    assert_eq!(names("postgres://anna@h/shop"), pair("anna", "shop"));
    assert_eq!(names("postgres://anna@h"), pair("anna", "anna"));
    assert_eq!(names("postgres://h/my%20shop"), pair("me", "my shop"));
    assert_eq!(names("postgres://a%40b:x@h/"), pair("a@b", "a@b"));
    assert_eq!(names("postgres://h/x?user=u&dbname=y"), pair("u", "y"));
    let secret = |url: &str| password(&settings(url), 0);
    assert_eq!(secret("postgres://anna@h"), None);
    assert_eq!(secret("postgres://anna:secret@h"), Some((b"secret".to_vec(), Origin::Url)));
    assert_eq!(secret("postgres://anna:p%40ss%3Aw%2frd%3F@h/x"), Some((b"p@ss:w/rd?".to_vec(), Origin::Url)));
    assert_eq!(secret("postgres://h?password=secret&user=anna"), Some((b"secret".to_vec(), Origin::Url)));
}

#[test]
fn choices() {
    let home = Home::new("choices");
    let environment = home.with(&[]);
    let settings = |settings: &str| Settings::new(&format!("postgres://h/x?{settings}"), "test", &environment).unwrap_or_else(|error| panic!("{settings}: {error}"));
    let usual = settings("");
    let roots = Roots::File { path: home.0.join(".postgresql/root.crt"), is_given: false };
    let encryption = Encryption { mode: Mode::Prefer, is_direct: false, roots, versions: TlsVersions { has_1_2: true, has_1_3: true }, sends_name: true };
    assert_eq!((usual.encryption.clone(), usual.logins, usual.binding, usual.wanted, usual.is_shuffled), (encryption.clone(), Logins::ALL, Binding::Prefer, Wanted::Any, false));
    assert_eq!((usual.patience, usual.application, usual.options), (Some(Duration::from_secs(30)), "test".to_string(), None));
    for (text, mode) in [("disable", Mode::Disable), ("allow", Mode::Allow), ("prefer", Mode::Prefer), ("require", Mode::Require), ("verify-ca", Mode::VerifyAuthority), ("verify-full", Mode::VerifyFull)] {
        assert_eq!(settings(&format!("sslmode={text}")).encryption, Encryption { mode, ..encryption.clone() });
    }
    assert_eq!(settings("ssl=true").encryption.mode, Mode::Require);
    assert_eq!(settings("sslrootcert=system").encryption, Encryption { mode: Mode::VerifyFull, roots: Roots::Public, ..encryption.clone() });
    assert_eq!(settings("sslrootcert=~/ca.pem&sslmode=verify-ca").encryption.roots, Roots::File { path: home.0.join("ca.pem"), is_given: true });
    let direct = settings("sslmode=require&sslnegotiation=direct&sslsni=0&ssl_min_protocol_version=TLSv1.3").encryption;
    assert_eq!((direct.is_direct, direct.sends_name, direct.versions), (true, false, TlsVersions { has_1_2: false, has_1_3: true }));
    assert_eq!(settings("ssl_max_protocol_version=TLSv1.2&ssl_min_protocol_version=TLSv1").encryption.versions, TlsVersions { has_1_2: true, has_1_3: false });
    let none = Logins { none: false, password: false, md5: false, scram: false };
    assert_eq!(settings("require_auth=scram-sha-256").logins, Logins { scram: true, ..none });
    assert_eq!(settings("require_auth=md5,none,gss").logins, Logins { md5: true, none: true, ..none });
    assert_eq!(settings("require_auth=!password,!none").logins, Logins { password: false, none: false, ..Logins::ALL });
    assert_eq!(settings("channel_binding=require").binding, Binding::Require);
    assert_eq!((settings("connect_timeout=5").patience, settings("connect_timeout=0").patience, settings("connect_timeout=-1").patience), (Some(Duration::from_secs(5)), None, None));
    assert_eq!((settings("target_session_attrs=prefer-standby").wanted, settings("load_balance_hosts=random").is_shuffled), (Wanted::PreferStandby, true));
    let named = settings("application_name=mine&options=-c%20geqo%3Doff");
    assert_eq!((&named.application[..], named.options.as_deref()), ("mine", Some("-c geqo=off")));
    // These make no difference.
    settings("keepalives=1&client_encoding=LATIN1&krbsrvname=x&gssencmode=disable&replication=off&sslcertmode=disable&min_protocol_version=3.0");
}

/// What's said first counts: the URL, the service, variables, and the file with passwords.
#[test]
fn places() {
    let home = Home::new("places");
    let service = "# mine\n[other]\nhost=wrong\n\n[shop]\nhost=service\nport = 7\npassword=from service\nsslmode=require\n[last]\nhost=wrong\n";
    home.write(".pg_service.conf", service, 0o644);
    fs::create_dir_all(home.0.join("shared")).unwrap();
    home.write("shared/pg_service.conf", "[shop]\nhost=wrong\n[all]\nhost=shared\n", 0o644);
    home.write("elsewhere", "[shop]\nhost=elsewhere\n", 0o644);
    let variables = [("PGHOST", "variable"), ("PGPORT", "8"), ("PGUSER", "anna"), ("PGPASSWORD", "from variable"), ("PGDATABASE", "sales"), ("PGSSLMODE", "disable"), ("PGAPPNAME", "")];
    let with = |more: &[(&str, &str)]| home.with(&[&variables[..], more].concat());
    let settings = |url: &str, environment: &Environment| Settings::new(url, "test", environment).unwrap_or_else(|error| panic!("{url}: {error}"));

    let of_variables = settings("postgres://", &with(&[]));
    assert_eq!((&of_variables.hosts[0].place, &of_variables.user[..], &of_variables.database[..], of_variables.encryption.mode, &of_variables.application[..]), (&host("variable", 8), "anna", "sales", Mode::Disable, "test"));
    assert_eq!(password(&of_variables, 0), Some((b"from variable".to_vec(), Origin::Variable("PGPASSWORD"))));
    let of_service = Origin::Service { name: "shop".into(), file: home.0.join(".pg_service.conf") };
    for (url, more) in [("postgres://?service=shop", vec![]), ("postgres://", vec![("PGSERVICE", "shop")])] {
        let settings = settings(url, &with(&more));
        assert_eq!((&settings.hosts[0].place, &settings.user[..], settings.encryption.mode), (&host("service", 7), "anna", Mode::Require));
        assert_eq!(password(&settings, 0), Some((b"from service".to_vec(), of_service.clone())));
    }
    let of_url = settings("postgres://url/x?service=shop&sslmode=prefer", &with(&[]));
    assert_eq!((&of_url.hosts[0].place, of_url.encryption.mode), (&host("url", 7), Mode::Prefer));
    assert_eq!(settings("postgres://?service=all", &home.with(&[])).hosts[0].place, host("shared", 5432));
    let elsewhere = home.0.join("elsewhere");
    assert_eq!(settings("postgres://?service=shop", &home.with(&[("PGSERVICEFILE", elsewhere.to_str().unwrap())])).hosts[0].place, host("elsewhere", 5432));
    assert_eq!(settings("postgres://?service=shop&servicefile=~/elsewhere", &home.with(&[])).hosts[0].place, host("elsewhere", 5432));
}

#[test]
fn password_files() {
    let home = Home::new("files");
    let content = "# h:5432:x:anna:commented\nbroken line\nh:5432:x:anna:from file\n*:5433:*:anna:pa\\:ss\\\\w\r\nlocalhost:*:*:me:secret\n/other:*:*:me:from file\n\\*:1:*:*:wrong\n*:2:*:*:*\n*:*:y:*:for any\nh:*:x:nobody:\n";
    home.write(".pgpass", content, 0o600);
    let environment = home.with(&[]);
    let file = Origin::PasswordFile(home.0.join(".pgpass"));
    let of = |url: &str| password(&Settings::new(url, "test", &environment).unwrap(), 0);
    let some = |text: &str| Some((text.as_bytes().to_vec(), file.clone()));
    for (url, expected) in [
        ("postgres://anna@h/x", some("from file")),
        ("postgres://anna@h/z", None),
        ("postgres://anna@g:5433/z", some("pa:ss\\w")),
        // The usual folder for a socket is this machine, and all others go by their name.
        ("postgres:///x", some("secret")),
        ("postgres://?host=/other", some("from file")),
        ("postgres://localhost/x", some("secret")),
        ("postgres://k:1/x", None),
        ("postgres://k:2/x", some("*")),
        ("postgres://k/y", some("for any")),
        ("postgres://nobody@h/x", None),
        ("postgres://anna:secret@h/x", Some((b"secret".to_vec(), Origin::Url))),
    ] {
        assert_eq!(of(url), expected, "{url}");
    }
    // Each server has its own.
    let several = Settings::new("postgres://anna@h,g:5433,k/x?port=5432,5433,9", "test", &environment).unwrap();
    assert_eq!([0, 1, 2].map(|host| password(&several, host)), [some("from file"), some("pa:ss\\w"), None]);

    home.write("others", content, 0o640);
    let others = Settings::new("postgres://anna@h/x?passfile=~/others", "test", &environment).unwrap();
    assert_eq!((password(&others, 0), others.ignored_file), (None, Some(home.0.join("others"))));
    let missing = Settings::new("postgres://anna@h/x?passfile=/nowhere", "test", &environment).unwrap();
    assert_eq!((password(&missing, 0), missing.ignored_file), (None, None));
    // Nobody has to look at it if there's another one.
    assert_eq!(Settings::new("postgres://anna:secret@h/x?passfile=~/others", "test", &environment).unwrap().ignored_file, None);
}

/// The word `hunter2` stands for all or a part of a password here, and it must never be in what we print.
#[test]
fn errors() {
    let home = Home::new("errors");
    home.write(".pg_service.conf", "[no-sign]\npassword hunter2\n[space]\npassword hunter2=x\n[within]\nservice=x\n[ldap]\nldap://hunter2\n[unsupported]\nsslcrl=x\n", 0o600);
    let environment = home.with(&[]);
    for (url, expected) in [
        ("http://hunter2", "start with `postgres://`"),
        ("host=x password=hunter2", "start with `postgres://`"),
        ("postgres://anna:hunter2%@h", "the password in the URL has a `%`"),
        ("postgres://anna:hunter2%4@h", "the password in the URL has a `%`"),
        ("postgres://anna:hunter2%00@h", "the password in the URL has a `%`"),
        ("postgres://anna:x@hunter2@h", "an `@` in the wrong place"),
        ("postgres://anna:hunter2/x@h", "an `@` in the wrong place"),
        ("postgres://anna:1/hunter2@h", "an `@` in the wrong place"),
        ("postgres://anna:hunter2/x", "a port from the URL isn't a number"),
        ("postgres://anna:hunter2:x/x", "more than one `:`"),
        ("postgres://h?password=hunter2@x", "a `?` before an `@`"),
        ("postgres://h/x?password=x&hunter2", "has no value"),
        ("postgres://h/x?password=x&hunter2=5", "a setting that PostgreSQL doesn't know"),
        ("postgres://h/x?sslmod=require", "a setting called `sslmod` that"),
        ("postgres://h/x?service=nothing", "there's no service `nothing`. It could be in `"),
        ("postgres://h/x?service=no-sign", "line 2 of `"),
        ("postgres://h/x?service=space", "something in line 4 that isn't a setting"),
        ("postgres://h/x?service=within", "something in line 6 that isn't a setting"),
        ("postgres://h/x?service=ldap", "LDAP"),
        ("postgres://h/x?service=unsupported", "don't check whether a certificate was revoked"),
        ("postgres://h/x?sslcert=x", "`sslcert` from the URL isn't supported, because we can't log in with a certificate"),
        ("postgres://h/x?requirepeer=postgres", "isn't supported"),
        ("postgres://h/x?gssencmode=require", "Kerberos"),
        ("postgres://h/x?sslmode=always", "`sslmode` from the URL has to be one of `prefer`, `disable`"),
        ("postgres://h/x?ssl=yes", "a setting called `ssl` that"),
        ("postgres://h/x?sslrootcert=system&sslmode=require", "needs `sslmode=verify-full`"),
        ("postgres://h/x?sslnegotiation=direct", "needs `sslmode=require` or more"),
        ("postgres://h/x?ssl_max_protocol_version=TLSv1.1&ssl_min_protocol_version=TLSv1", "no version of TLS left"),
        ("postgres://h/x?require_auth=gss", "no way to log in that's supported"),
        ("postgres://h/x?require_auth=md5,!none", "with and without a `!`"),
        ("postgres://h/x?require_auth=magic", "isn't a way to log in"),
        ("postgres://h/x?connect_timeout=soon", "a number of seconds"),
        ("postgres://h/x?hostaddr=h", "an IP address"),
        ("postgres://a,b/x?port=1,2,3", "there are 2 servers"),
        ("postgres://h:0/x", "from 1 to 65535"),
        ("postgres://h:65536/x", "from 1 to 65535"),
        ("postgres://[::1/x", "brackets"),
        ("postgres://::1/x", "brackets"),
        ("postgres://?host=%40abstract", "aren't supported"),
        ("postgres://h/%FF", "`dbname` from the URL isn't valid UTF-8"),
    ] {
        let error = Settings::new(url, "test", &environment).expect_err(url);
        let texts = [error.to_string(), format!("{error:?}")];
        assert!(matches!(error, Error::Settings(_)) && texts[0].contains(expected), "{url}: {error}");
        assert!(!texts.iter().any(|text| text.contains("hunter2")), "{url}: {error}");
    }
    let settings = Settings::new("postgres://anna:hunter2@h/x", "test", &environment).unwrap();
    assert!(!format!("{settings:?} {:#?}", settings).contains("hunter2") && format!("{settings:?}").contains("(secret)"));
    let nobody = Environment { user: None, ..home.with(&[]) };
    assert!(Settings::new("postgres://h", "test", &nobody).unwrap_err().to_string().contains("as which user"));
    // A variable that's unsafe to ignore is an error, and others don't matter.
    assert!(Settings::new("postgres://h", "test", &home.with(&[("PGSSLCRL", "x")])).unwrap_err().to_string().contains("`sslcrl` from `PGSSLCRL` isn't supported"));
    assert!(Settings::new("postgres://h", "test", &home.with(&[("PGSSLCERT", "x")])).is_ok());
}
