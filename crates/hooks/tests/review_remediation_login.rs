use std::sync::{Arc, Mutex};

use domain::{Site, SiteId};
use hooks::{CheckInPlugin, HookPipeline, HttpPost, LoginPlugin, PluginError, SiteCredentials};
use indexer::{Browser, BrowserConfig, IndexerError, PageSession};

struct Credentials(Mutex<Site>);
impl SiteCredentials for Credentials {
    fn load(&self, _: SiteId) -> Result<Site, PluginError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn save(&self, site: &Site) -> Result<(), PluginError> {
        *self.0.lock().unwrap() = site.clone();
        Ok(())
    }
}

fn credentials(cookie: Option<&str>) -> Credentials {
    Credentials(Mutex::new(Site {
        id: SiteId::new(),
        name: "fixture".into(),
        url: "https://pt.invalid".into(),
        profile_id: "demo".into(),
        cookie: cookie.map(str::to_string),
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: Some("http://fixture.invalid".into()),
        downloader_id: None,
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Http,
        browser_search: false,
        timezone: "UTC".into(),
    }))
}

struct Reply(&'static str);
impl HttpPost for Reply {
    fn get(&self, _: &str, _: Option<&str>, _: Option<&str>) -> Result<String, PluginError> {
        Ok(self.0.into())
    }
    fn post(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<String, PluginError> {
        Ok(self.0.into())
    }
}

const BAD_PAGES: &[&str] = &[
    "<html><form action='takelogin.php'><input name='password'/></form></html>",
    "<html><form><input name='captcha'/></form></html>",
    "<html>unknown response</html>",
    "Set-Cookie: uid=unverified\n<html>unknown response</html>",
    "<html><form action='takelogin.php'><input name='password'/></form>签到成功</html>",
    "<html><script>var message = '签到成功';</script></html>",
    "<html>如果签到成功，会看到奖励。</html>",
    "<html>未签到成功</html>",
    "<html><input name='CAPTCHA'>签到成功</html>",
    "<html><div>签到失败</div><div>签到成功</div></html>",
];

#[test]
fn fetched_login_form_challenge_and_unknown_page_never_authenticate() {
    for &body in BAD_PAGES {
        let store = credentials(Some("uid=valid; pass=secret"));
        let before = store.0.lock().unwrap().clone();
        assert!(
            LoginPlugin::http(&HookPipeline::new(), &store, &Reply(body))
                .login(before.id)
                .is_err(),
            "{body}"
        );
        assert_eq!(store.0.lock().unwrap().cookie, before.cookie);
    }
}

#[test]
fn english_completed_and_already_completed_accept_normalized_whitespace() {
    for body in [
        "<div>Attendance successful</div>",
        "<div>Check-in \n successful!</div>",
        "<div>You have\t already attended.</div>",
        "<div>Attendance <strong>successful</strong>!</div>",
    ] {
        let store = credentials(Some("uid=valid"));
        let id = store.0.lock().unwrap().id;
        let result = CheckInPlugin::http(&HookPipeline::new(), &store, &Reply(body)).check_in(id);
        assert!(result.is_ok(), "{body}: {result:?}");
    }
}

#[test]
fn split_negative_conditional_and_help_never_confirm_or_save_cookies() {
    for body in [
        "Set-Cookie: uid=unverified\n<div>未<span>签到成功</span></div>",
        "<div>如果<span>签到成功</span>，会看到奖励。</div>",
        "<div>如果<div>签到成功</div>会看到奖励。</div>",
        "<div>签到成功后会显示奖励</div>",
        "<div>签到成功！如果未获得奖励，请重试。</div>",
        "<div>签到成功！表示您可以领取奖励。</div>",
        "<div>签到成功！<span>这是帮助示例。</span></div>",
        "<aside class='help'><div>签到成功</div></aside>",
        "<div>帮助：<div>签到成功</div></div>",
        "<div>If <span>Attendance successful</span>, a reward will show.</div>",
        "<div>If <div>Attendance successful</div>, refresh this page.</div>",
        "<div class='instructions'><p>You have already attended</p></div>",
        "<div hidden>签到成功</div>",
        "<div aria-hidden='true'><span>签到成功</span></div>",
        "<div style='display: none'>签到成功</div>",
        "<div style='visibility: hidden'>签到成功</div>",
        "<style>签到成功</style><noscript>签到成功</noscript>",
        "Set-Cookie: uid=unverified\n<div>签到<span>失败</span></div><div>签到成功</div>",
        "<div>签到<div>失败</div></div><div>签到成功</div>",
        "<span class='help'>签到成功</span>",
        "<div>如果<span>签到成功</span>，获得 10 魔力</div>",
        "<div>签到成功！<span>获得 10 魔力</span>，请阅读说明。</div>",
        "<div>Check-in <span>failed</span></div><div>签到成功</div>",
        "<div>签到成功！获得奖励请查看帮助。</div>",
    ] {
        let store = credentials(Some("uid=valid"));
        let before = store.0.lock().unwrap().clone();
        let result =
            CheckInPlugin::http(&HookPipeline::new(), &store, &Reply(body)).check_in(before.id);
        assert!(result.is_err(), "{body}");
        assert_eq!(store.0.lock().unwrap().cookie, before.cookie, "{body}");
    }
}

#[test]
fn split_reward_confirmation_still_passes() {
    for body in [
        "<div>签到<span>成功</span>！获得 <b>10</b> 魔力</div>",
        "<div>您今天已经<span>签到过了</span>！</div>",
        "<div hidden>帮助：签到成功</div><div>签到成功！获得 10 魔力</div>",
        "<main><div>签到成功！获得 10 魔力</div></main><footer><a>帮助</a></footer>",
        "<main><div>Attendance successful</div></main><footer><a>Help</a></footer>",
        "<main><div>签到成功</div><span>帮助</span></main>",
        "<main><div>签到成功</div><a href='/help'>帮助</a></main>",
    ] {
        let store = credentials(Some("uid=valid"));
        let id = store.0.lock().unwrap().id;
        let result = CheckInPlugin::http(&HookPipeline::new(), &store, &Reply(body)).check_in(id);
        assert!(result.is_ok(), "{body}: {result:?}");
    }
}

#[test]
fn visible_success_with_reward_text_is_confirmed() {
    let store = credentials(Some("uid=valid"));
    let id = store.0.lock().unwrap().id;
    let reply = Reply("<html><div>签到成功！获得 10 魔力</div></html>");
    assert!(
        CheckInPlugin::http(&HookPipeline::new(), &store, &reply)
            .check_in(id)
            .is_ok()
    );
}

#[test]
fn check_in_requires_verified_success_not_transport_success_or_cookie_rotation() {
    for &body in BAD_PAGES {
        let store = credentials(Some("uid=valid; pass=secret"));
        let before = store.0.lock().unwrap().clone();
        assert!(
            CheckInPlugin::http(&HookPipeline::new(), &store, &Reply(body))
                .check_in(before.id)
                .is_err(),
            "{body}"
        );
        assert_eq!(store.0.lock().unwrap().cookie, before.cookie);
    }
}

#[test]
fn conflicting_check_in_confirmation_is_not_success() {
    let store = credentials(Some("uid=valid"));
    let id = store.0.lock().unwrap().id;
    let reply = Reply("<html><div>签到失败</div><div>签到成功</div></html>");
    assert!(
        CheckInPlugin::http(&HookPipeline::new(), &store, &reply)
            .check_in(id)
            .is_err()
    );
}

#[test]
fn missing_login_credentials_are_actionable_not_empty_submission() {
    let store = credentials(None);
    let id = store.0.lock().unwrap().id;
    let result = LoginPlugin::http(
        &HookPipeline::new(),
        &store,
        &Reply("Set-Cookie: uid=fabricated"),
    )
    .login(id);
    assert!(result.is_err());
    assert!(store.0.lock().unwrap().cookie.is_none());
}

struct Page(&'static str);
impl PageSession for Page {
    fn goto(&self, _: &str) -> Result<(), IndexerError> {
        Ok(())
    }
    fn content(&self) -> Result<String, IndexerError> {
        Ok(self.0.into())
    }
}

#[test]
fn browser_login_never_fabricates_cookie_from_an_unverified_page() {
    for &body in BAD_PAGES {
        let store = credentials(Some("uid=valid; pass=secret"));
        let before = store.0.lock().unwrap().clone();
        let browser = Browser::with_opener(BrowserConfig::enabled_for_test(), move |_| {
            Ok(Arc::new(Page(body)) as Arc<dyn PageSession>)
        });
        assert!(
            LoginPlugin::browser(&HookPipeline::new(), &store, &browser)
                .login(before.id)
                .is_err()
        );
        assert_eq!(store.0.lock().unwrap().cookie, before.cookie);
    }
}

#[test]
fn hook_dispatch_without_a_transport_is_not_a_completed_check_in() {
    let store = credentials(Some("uid=valid"));
    let id = store.0.lock().unwrap().id;
    assert!(
        CheckInPlugin::new(&HookPipeline::new(), &store)
            .check_in(id)
            .is_err()
    );
}

#[test]
fn profile_specific_authentication_evidence_can_be_injected() {
    let store = credentials(Some("uid=valid"));
    let id = store.0.lock().unwrap().id;
    let policy = hooks::NexusPhpPolicy::new(Some("#profile-auth".into()));
    let bus = HookPipeline::new();
    let reply = Reply("<html><div id='profile-auth'>Authenticated</div></html>");
    assert!(
        LoginPlugin::http(&bus, &store, &reply)
            .with_policy(&policy)
            .login(id)
            .is_ok()
    );
    assert!(LoginPlugin::http(&bus, &store, &reply).login(id).is_err());
}

struct AttendancePolicy;
impl hooks::SiteResponsePolicy for AttendancePolicy {
    fn authenticated(&self, _: &Site, _: &str) -> Result<(), PluginError> {
        Err(PluginError::Fetch("not an authentication contract".into()))
    }
    fn check_in(&self, _: &Site, body: &str) -> Result<hooks::CheckInOutcome, PluginError> {
        match body {
            "profile-complete" => Ok(hooks::CheckInOutcome::Completed),
            "profile-already-complete" => Ok(hooks::CheckInOutcome::AlreadyCompleted),
            _ => Err(PluginError::Fetch("unverified profile outcome".into())),
        }
    }
}

#[test]
fn profile_specific_completed_and_already_completed_contracts_can_be_injected() {
    let store = credentials(Some("uid=valid"));
    let id = store.0.lock().unwrap().id;
    let bus = HookPipeline::new();
    for body in ["profile-complete", "profile-already-complete"] {
        let reply = Reply(body);
        assert!(
            CheckInPlugin::http(&bus, &store, &reply)
                .with_policy(&AttendancePolicy)
                .check_in(id)
                .is_ok()
        );
    }
    assert!(
        CheckInPlugin::http(&bus, &store, &Reply("unknown"))
            .with_policy(&AttendancePolicy)
            .check_in(id)
            .is_err()
    );
}

#[test]
fn confirmed_success_and_already_checked_in_are_both_valid_outcomes() {
    for body in [
        "<html>签到成功</html>",
        "<html>您今天已经签到过了</html>",
        "拒绝访问：已签到，无需再签",
        "<div>已签到，无需再签</div>",
        "<div>已签到！</div>",
    ] {
        let store = credentials(Some("uid=valid"));
        let id = store.0.lock().unwrap().id;
        assert!(
            CheckInPlugin::http(&HookPipeline::new(), &store, &Reply(body))
                .check_in(id)
                .is_ok(),
            "expected Ok for {body}"
        );
    }
    for bad in ["<div>拒绝访问</div>", "<div>未签到</div>"] {
        let store = credentials(Some("uid=valid"));
        let id = store.0.lock().unwrap().id;
        assert!(
            CheckInPlugin::http(&HookPipeline::new(), &store, &Reply(bad))
                .check_in(id)
                .is_err(),
            "expected Err for {bad}"
        );
    }
}

#[test]
fn audiences_profile_authenticates_serialized_userbar_logout_action() {
    let snap = indexer::RegistrySnapshot::builtin().unwrap();
    let profile = snap.profile("audiences").unwrap();
    let policy = hooks::NexusPhpPolicy::new(profile.login_success_css.clone());
    let bus = HookPipeline::new();

    let authed_html = r#"<html><body><span class="torrent-uploader-wrap site-userbar__name" data-uploader-actions="[{&quot;label&quot;:&quot;退出&quot;,&quot;href&quot;:&quot;logout.php&quot;}]">user</span></body></html>"#;
    let store = credentials(Some("uid=valid"));
    let id = store.0.lock().unwrap().id;
    assert!(
        LoginPlugin::http(&bus, &store, &Reply(authed_html))
            .with_policy(&policy)
            .login(id)
            .is_ok(),
        "expected audiences serialized userbar logout action to authenticate"
    );

    let guest_html = "<html><div>Guest</div></html>";
    assert!(
        LoginPlugin::http(&bus, &store, &Reply(guest_html))
            .with_policy(&policy)
            .login(id)
            .is_err(),
        "expected guest html to fail authentication"
    );
}

#[test]
fn pterclub_repeat_notice_and_hhanclub_nth_summary_confirm_checkin_while_instructional_stays_rejected()
 {
    let policy = hooks::NexusPhpPolicy::default();
    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "PT".into(),
        url: "https://pt.example".into(),
        profile_id: "pterclub".into(),
        cookie: Some("uid=valid".into()),
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Http,
        browser_search: false,
        timezone: "Asia/Shanghai".into(),
    };
    let pter_html = r#"<html><body><table><tr><td class="embedded"><h2>抱歉</h2><table><tr><td class="text" style="white-space: pre-line">您今天已经签到过了，请勿重复刷新。</td></tr></table></td></tr></table></body></html>"#;
    assert_eq!(
        hooks::SiteResponsePolicy::check_in(&policy, &site, pter_html).unwrap(),
        hooks::CheckInOutcome::AlreadyCompleted
    );

    let hhan_html = r#"<html><body><div><p class="register-now-info register-info">这是您的第874次签到，已连续签到75天，本次签到获得380个憨豆。你目前拥有补签卡0张。</p></div></body></html>"#;
    assert!(
        hooks::SiteResponsePolicy::check_in(&policy, &site, hhan_html).is_ok(),
        "expected HHanClub nth check-in summary to confirm"
    );

    for bad in [
        "<div>如果这是您的第874次签到，已连续签到75天，本次签到获得380个憨豆。</div>",
        "<div>您今天已经签到过了，如果未签到请刷新。</div>",
    ] {
        assert!(
            hooks::SiteResponsePolicy::check_in(&policy, &site, bad).is_err(),
            "expected instructional text to be rejected: {bad}"
        );
    }
}

#[test]
fn heavy_nexusphp_attendance_html_verifies_within_millisecond_budget() {
    use std::fmt::Write as _;

    let policy = hooks::NexusPhpPolicy::default();
    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "HeavyPT".into(),
        url: "https://pt.example".into(),
        profile_id: "hhanclub".into(),
        cookie: Some("uid=valid".into()),
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Http,
        browser_search: false,
        timezone: "Asia/Shanghai".into(),
    };
    let mut html = String::from("<html><body><div class=\"page\"><table><tbody><tr><td>");
    for _ in 0..8 {
        html.push_str("<div>");
    }
    for i in 0..2500 {
        let _ = write!(html, "<div class=\"cell\"><span>item {i}</span></div>");
    }
    html.push_str("<p class=\"register-now-info\">这是您的第874次签到，已连续签到75天，本次签到获得380个憨豆。</p>");
    for _ in 0..8 {
        html.push_str("</div>");
    }
    html.push_str("</td></tr></tbody></table></div></body></html>");

    let start = std::time::Instant::now();
    let res = hooks::SiteResponsePolicy::check_in(&policy, &site, &html);
    let elapsed = start.elapsed();
    assert!(res.is_ok(), "heavy attendance html must verify: {res:?}");
    assert!(
        elapsed < std::time::Duration::from_millis(250),
        "NexusPhpPolicy::check_in took {elapsed:?} on 2500-node html (must not be O(N^3)/O(N^4))"
    );
}

#[test]
fn btschool_addbonus_check_in_uses_get_and_confirms_award_or_absent_button() {
    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "BTSchool".into(),
        url: "https://pt.btschool.club".into(),
        profile_id: "btschool".into(),
        cookie: Some("c_secure_uid=1".into()),
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Http,
        browser_search: false,
        timezone: "Asia/Shanghai".into(),
    };
    let policy = hooks::NexusPhpPolicy::default().with_check_in_path("/index.php?action=addbonus");

    assert_eq!(
        hooks::SiteResponsePolicy::check_in(
            &policy,
            &site,
            "<html><body><a href='logout.php'>退出</a><p>今天签到您获得 42 点魔力值</p></body></html>",
        )
        .unwrap(),
        hooks::CheckInOutcome::Completed
    );
    assert_eq!(
        hooks::SiteResponsePolicy::check_in(
            &policy,
            &site,
            "<html><body><table id='info_block'><tr><td><a href='userdetails.php?id=1'>user</a><a href='logout.php'>退出</a><a href='mybonus.php'>魔力值</a>: 1000</td></tr></table><nav><a href='torrents.php'>种子</a></nav><div id='knews'><h2>最近消息</h2></div></body></html>",
        )
        .unwrap(),
        hooks::CheckInOutcome::AlreadyCompleted
    );
    assert!(
        hooks::SiteResponsePolicy::check_in(
            &policy,
            &site,
            "<html><body><a href='logout.php'>退出</a><a href='index.php?action=addbonus'>每日签到</a></body></html>",
        )
        .is_err(),
        "still-visible addbonus button must not pass as checked in"
    );
    assert!(
        hooks::SiteResponsePolicy::check_in(
            &policy,
            &site,
            "<html><body><form action='takelogin.php'>登录</form></body></html>",
        )
        .is_err(),
        "unauthenticated page must fail even when addbonus link is absent"
    );
    // Default /attendance.php policy must still reject plain authenticated index.php.
    assert!(
        hooks::SiteResponsePolicy::check_in(
            &hooks::NexusPhpPolicy::default(),
            &site,
            "<html><body><a href='logout.php'>退出</a><span>魔力值: 1000</span></body></html>",
        )
        .is_err()
    );

    // CheckInPlugin with query-string check_in_path must issue HTTP GET to that exact path.
    struct SpyGetHttp {
        get_urls: std::sync::Mutex<Vec<String>>,
        post_urls: std::sync::Mutex<Vec<String>>,
    }
    impl hooks::HttpPost for SpyGetHttp {
        fn post(
            &self,
            url: &str,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<String, hooks::PluginError> {
            self.post_urls.lock().unwrap().push(url.to_string());
            Ok(String::new())
        }
        fn get(
            &self,
            url: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<String, hooks::PluginError> {
            self.get_urls.lock().unwrap().push(url.to_string());
            Ok("<html><body><a href='logout.php'>退出</a><p>今天签到您获得 18 点魔力值</p></body></html>".into())
        }
    }
    struct OneSite(std::sync::Mutex<domain::Site>);
    impl hooks::SiteCredentials for OneSite {
        fn load(&self, _: domain::SiteId) -> Result<domain::Site, hooks::PluginError> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn save(&self, s: &domain::Site) -> Result<(), hooks::PluginError> {
            *self.0.lock().unwrap() = s.clone();
            Ok(())
        }
    }
    let http = SpyGetHttp {
        get_urls: Default::default(),
        post_urls: Default::default(),
    };
    let creds = OneSite(std::sync::Mutex::new(site.clone()));
    let bus = hooks::HookPipeline::new();
    hooks::CheckInPlugin::http(&bus, &creds, &http)
        .with_policy(&policy)
        .with_check_in_path("/index.php?action=addbonus")
        .check_in(site.id)
        .expect("GET /index.php?action=addbonus check-in must succeed");
    assert_eq!(
        *http.get_urls.lock().unwrap(),
        vec!["https://pt.btschool.club/index.php?action=addbonus".to_string()]
    );
    assert!(http.post_urls.lock().unwrap().is_empty());
}

#[test]
fn btschool_addbonus_rejects_stdmsg_errors_and_arbitrary_authenticated_pages() {
    let site = domain::Site {
        id: domain::SiteId::new(),
        name: "BTSchool".into(),
        url: "https://pt.btschool.club".into(),
        profile_id: "btschool".into(),
        cookie: Some("c_secure_uid=1".into()),
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: domain::MaintenanceVia::Http,
        browser_search: false,
        timezone: "Asia/Shanghai".into(),
    };
    let policy = hooks::NexusPhpPolicy::default().with_check_in_path("/index.php?action=addbonus");

    let bad_pages = [
        // Bare authenticated page without index markers
        "<html><body><a href='logout.php'>退出</a><span>魔力值: 1000</span></body></html>",
        // Rules / messages page with standard NexusPHP header but no index sections
        "<html><body><table id='info_block'><tr><td><a href='logout.php'>退出</a><a href='mybonus.php'>魔力值</a>: 1000</td></tr></table><nav><a href='torrents.php'>种子</a></nav><h2>站点规则</h2><p>请遵守规则</p></body></html>",
        // NexusPHP stdmsg error / rate-limit / warning / maintenance boxes
        "<html><body><table id='info_block'><tr><td><a href='logout.php'>退出</a><a href='mybonus.php'>魔力值</a>: 1000</td></tr></table><nav><a href='torrents.php'>种子</a></nav><div id='knews'></div><table><tr><td class='embedded'><h2>错误</h2><table><tr><td class='text'>操作过于频繁，请稍后再试</td></tr></table></td></tr></table></body></html>",
        "<html><body><table id='info_block'><tr><td><a href='logout.php'>退出</a><a href='mybonus.php'>魔力值</a>: 1000</td></tr></table><nav><a href='torrents.php'>种子</a></nav><div id='shoutbox'></div><table><tr><td class='embedded'><h2>警告</h2><table><tr><td class='text'>您的账号受到限制</td></tr></table></td></tr></table></body></html>",
        "<html><body><table id='info_block'><tr><td><a href='logout.php'>退出</a><a href='mybonus.php'>魔力值</a>: 1000</td></tr></table><nav><a href='torrents.php'>种子</a></nav><div id='knews'></div><div class='stdmsg'>站点维护中，暂停签到</div></body></html>",
    ];
    for body in bad_pages {
        assert!(
            hooks::SiteResponsePolicy::check_in(&policy, &site, body).is_err(),
            "must reject non-settled/error page: {body}"
        );
    }

    // Bonus award summary with trailing clause must succeed, while instructional help prose fails.
    for ok_body in [
        "<html><body><p>今天签到您获得10点魔力值，连续签到3天</p></body></html>",
        "<html><body><p>今日签到您获得 25.5 魔力值！明天再来</p></body></html>",
    ] {
        assert_eq!(
            hooks::SiteResponsePolicy::check_in(&policy, &site, ok_body).unwrap(),
            hooks::CheckInOutcome::Completed,
            "expected Completed for: {ok_body}"
        );
    }
    for bad_summary in [
        "<html><body><p>今天签到您获得10点魔力值，如果未到账请查看帮助</p></body></html>",
        "<html><body><p>今天签到您获得10个苹果，连续签到3天</p></body></html>",
    ] {
        assert!(
            hooks::SiteResponsePolicy::check_in(&policy, &site, bad_summary).is_err(),
            "expected Err for: {bad_summary}"
        );
    }
}
