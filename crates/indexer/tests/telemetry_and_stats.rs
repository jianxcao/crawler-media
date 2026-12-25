use std::collections::HashMap;
use std::sync::Arc;

use domain::{MaintenanceVia, Site, SiteId};
use indexer::{FetchRequest, Fetcher, Indexer, IndexerError, RegistrySnapshot};
use parking_lot::Mutex;

fn nexus_site(profile_id: &str, tz: &str) -> Site {
    Site {
        id: SiteId::new(),
        name: profile_id.into(),
        url: "https://pt.example/".into(),
        profile_id: profile_id.into(),
        cookie: Some("c_secure_uid=1; c_secure_pass=ok".into()),
        api_key: None,
        rss_url: Some("https://pt.example/torrentrss.php".into()),
        proxy: None,
        rate_limit_per_minute: Some(600),
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: MaintenanceVia::Http,
        browser_search: false,
        timezone: tz.into(),
    }
}

struct MapFetcher(Mutex<HashMap<String, Result<String, String>>>);

impl Fetcher for MapFetcher {
    fn fetch(&self, req: &FetchRequest) -> Result<String, IndexerError> {
        let key = if req.url.ends_with("/index.php") || req.url.ends_with("index.php") {
            "index".to_string()
        } else {
            req.key.clone()
        };
        match self.0.lock().get(&key).cloned() {
            Some(Ok(body)) => Ok(body),
            Some(Err(msg)) => Err(IndexerError::Fetch(msg)),
            None => Err(IndexerError::Fetch(format!("missing fixture for {key}"))),
        }
    }
}

#[test]
fn html_parser_normalizes_categories_extracts_free_2x_and_avoids_upload_time_as_free_until() {
    let site = nexus_site("audiences", "Asia/Shanghai");
    let html = r#"<!doctype html><html><body>
<div class="site-userbar__name" data-uploader-actions="logout.php">user</div>
<table class="torrents"><tbody>
<tr>
  <td><a href="?cat=402">剧集</a></td>
  <td>
    <a href="details.php?id=101">Show.S01E01.1080p</a>
    <img class="pro_free2up" alt="2X Free" />
    <span title="2026-11-28 20:00:00">剩余：1天</span>
    <a href="download.php?id=101">dl</a>
  </td>
  <td></td>
  <td><span title="2026-11-27 10:00:00">3小时</span></td>
  <td>20.00 GB</td>
  <td>15</td>
  <td>3</td>
  <td>20</td>
</tr>
<tr>
  <td><a href="?cat=401">电影</a></td>
  <td>
    <a href="details.php?id=102">Movie.2026.2160p</a>
    <img class="pro_free" alt="Free" />
    <a href="download.php?id=102">dl</a>
  </td>
  <td></td>
  <td><span title="2026-11-20 09:00:00">7天</span></td>
  <td>10.00 GB</td>
  <td>8</td>
  <td>1</td>
  <td>5</td>
</tr>
</tbody></table></body></html>"#;

    let indexer = Indexer::new(
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(MapFetcher(Mutex::new(HashMap::from([(
            format!("search:{}", site.id),
            Ok(html.to_string()),
        )])))),
    );
    let outcome = indexer.search(&[site], "");
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    assert_eq!(outcome.torrents.len(), 2);

    let tv = &outcome.torrents[0];
    assert_eq!(tv.category.as_deref(), Some("tv"));
    assert!(tv.free);
    assert!(tv.free_2x);
    // 2026-11-28 20:00:00 Asia/Shanghai (+08:00) == 2026-11-28T12:00:00Z = 1795867200
    assert_eq!(tv.free_until, Some(1_795_867_200));

    let movie = &outcome.torrents[1];
    assert_eq!(movie.category.as_deref(), Some("movie"));
    assert!(movie.free);
    assert!(!movie.free_2x);
    assert_eq!(
        movie.free_until, None,
        "upload_time span[title] must never be mistaken for free_until"
    );
}

#[test]
fn rss_parser_normalizes_common_category_labels() {
    let site = nexus_site("demo", "UTC");
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>demo</title>
  <item><title>Series.S01E01</title><enclosure url="https://pt.example/download.php?id=1" length="1024" /><category>剧集</category><free>1</free></item>
  <item><title>Anime.EP01</title><enclosure url="https://pt.example/download.php?id=2" length="1024" /><category>Anime</category><free>yes</free></item>
  <item><title>Doc.Film</title><enclosure url="https://pt.example/download.php?id=3" length="1024" /><category>纪录片</category><free>true</free></item>
  <item><title>Album.FLAC</title><enclosure url="https://pt.example/download.php?id=4" length="1024" /><category>音乐</category></item>
</channel></rss>"#;

    let indexer = Indexer::new(
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(MapFetcher(Mutex::new(HashMap::from([(
            format!("rss:{}", site.id),
            Ok(xml.to_string()),
        )])))),
    );
    let out = indexer.rss(&[site]);
    assert!(out.failures.is_empty(), "{:?}", out.failures);
    let cats: Vec<_> = out.torrents.iter().map(|t| t.category.as_deref()).collect();
    assert_eq!(
        cats,
        vec![
            Some("tv"),
            Some("anime"),
            Some("documentary"),
            Some("music")
        ]
    );
}

#[test]
fn fetch_user_stats_parses_nexusphp_chinese_english_and_auth_failures() {
    let site = nexus_site("audiences", "UTC");
    let bodies = Arc::new(MapFetcher(Mutex::new(HashMap::from([(
        "index".into(),
        Ok(r#"<html><body>
<div class="site-userbar__name" data-uploader-actions="logout.php">alice</div>
<table id="info_block"><tr><td>
  <span>分享率: 3.000</span>
  <span>上传量: 1,024.00 GiB</span>
  <span>下载量: 512.00 GiB</span>
</td></tr></table></body></html>"#
            .into()),
    )]))));
    let indexer = Indexer::new(RegistrySnapshot::builtin().unwrap(), bodies.clone());
    let stats = indexer.fetch_user_stats(&site).unwrap().unwrap();
    assert_eq!(
        stats,
        (
            1024 * 1024 * 1024 * 1024, // 1024 GiB = 1 TiB
            512 * 1024 * 1024 * 1024,
        )
    );

    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body><a href="logout.php">Logout</a>
        <div id="info_block">Uploaded: 2.00 TB &nbsp; Downloaded: 1.00 TB</div>
        </body></html>"#
            .into()),
    );
    let en = indexer.fetch_user_stats(&site).unwrap().unwrap();
    assert_eq!(en, (2 * 1024_u64.pow(4), 1024_u64.pow(4)));

    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body><form action="takelogin.php"><input name="password"/></form></body></html>"#
            .into()),
    );
    assert!(indexer.fetch_user_stats(&site).is_err());

    bodies.0.lock().insert(
        "index".into(),
        Ok("<html><body><div>no stats</div><a href='logout.php'>out</a></body></html>".into()),
    );
    assert_eq!(indexer.fetch_user_stats(&site).unwrap(), None);
}

#[test]
fn fetch_user_stats_detail_parses_nexusphp_full_fields_and_keeps_unknowns_none() {
    let site = nexus_site("audiences", "UTC");
    let bodies = Arc::new(MapFetcher(Mutex::new(HashMap::from([(
        "index".into(),
        Ok(r#"<html><body>
<table id="info_block"><tr><td>
  <a href="userdetails.php?id=42" class="PowerUser_Name">alice</a>
  <span>等级: Power User</span>
  <span>魔力值: 12,345.6</span>
  <span>分享率: 4.500</span>
  <span>上传量: 9.00 TiB</span>
  <span>下载量: 2.00 TiB</span>
  <span>当前做种: 128</span>
  <span>做种体积: 3.50 TiB</span>
  <a href="logout.php">退出</a>
</td></tr></table></body></html>"#
            .into()),
    )]))));
    let indexer = Indexer::new(RegistrySnapshot::builtin().unwrap(), bodies.clone());
    let detail = indexer.fetch_user_stats_detail(&site).unwrap().unwrap();
    assert_eq!(detail.uploaded, Some(9 * 1024_u64.pow(4)));
    assert_eq!(detail.downloaded, Some(2 * 1024_u64.pow(4)));
    assert_eq!(detail.ratio, Some(4.5));
    assert_eq!(detail.bonus, Some(12345.6));
    assert_eq!(detail.seeding, Some(128));
    assert_eq!(
        detail.seeding_size,
        Some((3.5 * 1024_f64.powi(4)).round() as u64)
    );
    assert_eq!(detail.username.as_deref(), Some("alice"));
    assert_eq!(detail.user_level.as_deref(), Some("Power User"));

    // Infinite ratio and missing optional fields remain None (never fake 0).
    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body>
<a href="logout.php">out</a>
<table id="info_block"><tr><td>
  <a href="userdetails.php?id=9" class="EliteUser_Name">bob</a>
  <span>分享率: 无限</span>
  <span>上传量: 500.00 GiB</span>
  <span>下载量: 0 B</span>
</td></tr></table></body></html>"#
            .into()),
    );
    let partial = indexer.fetch_user_stats_detail(&site).unwrap().unwrap();
    assert_eq!(partial.uploaded, Some(500 * 1024_u64.pow(3)));
    assert_eq!(partial.downloaded, Some(0));
    assert_eq!(partial.ratio, None);
    assert_eq!(partial.bonus, None);
    assert_eq!(partial.seeding, None);
    assert_eq!(partial.seeding_size, None);
    assert_eq!(partial.username.as_deref(), Some("bob"));
    assert_eq!(partial.user_level.as_deref(), Some("EliteUser"));
}

#[test]
fn fetch_user_stats_detail_parses_mteam_member_profile_api() {
    let mut site = nexus_site("mteam", "Asia/Shanghai");
    site.url = "https://api.m-team.cc".into();
    site.cookie = None;
    site.api_key = Some("mt-secret".into());

    struct MTeamFetcher;
    impl Fetcher for MTeamFetcher {
        fn fetch(&self, req: &FetchRequest) -> Result<String, IndexerError> {
            assert!(req.url.ends_with("/api/member/profile"), "url={}", req.url);
            assert_eq!(req.api_key.as_deref(), Some("mt-secret"));
            Ok(r#"{
              "code": "0",
              "message": "SUCCESS",
              "data": {
                "id": "1001",
                "username": "mtuser",
                "role": "10",
                "memberCount": {
                  "uploaded": "1099511627776",
                  "downloaded": "274877906944",
                  "shareRate": "4.0",
                  "bonus": "5432.25"
                }
              }
            }"#
            .into())
        }
    }

    let indexer = Indexer::new(RegistrySnapshot::builtin().unwrap(), Arc::new(MTeamFetcher));
    let detail = indexer.fetch_user_stats_detail(&site).unwrap().unwrap();
    assert_eq!(detail.uploaded, Some(1099511627776));
    assert_eq!(detail.downloaded, Some(274877906944));
    assert_eq!(detail.ratio, Some(4.0));
    assert_eq!(detail.bonus, Some(5432.25));
    assert_eq!(detail.username.as_deref(), Some("mtuser"));
    assert_eq!(detail.user_level.as_deref(), Some("10"));
    assert_eq!(detail.seeding, None);
    assert_eq!(detail.seeding_size, None);

    // Legacy tuple method also works through delegation.
    assert_eq!(
        indexer.fetch_user_stats(&site).unwrap(),
        Some((1099511627776, 274877906944))
    );
}

#[test]
fn fetch_user_stats_detail_fetches_html_for_hybrid_hdarea_with_both_api_key_and_cookie() {
    let mut site = nexus_site("hdarea", "Asia/Shanghai");
    site.url = "https://hdarea.club".into();
    site.api_key = Some("hd-api-key".into());
    site.cookie = Some("c_secure_uid=109134; c_secure_pass=ok".into());

    let html = r#"<html><body>
<table id="info_block" cellpadding="0" cellspacing="0" border="0" width="100%"><tr><td>
  <span class="medium">欢迎回来, <span class="nowrap"><a href="userdetails.php?id=109134" class='EliteUser_Name'><b>jianxcao</b></a></span>
  [<a href="logout.php">退出</a>]
  <font class='color_bonus'>魔力值 </font>[<a href="mybonus.php">使用</a>]: 21,627,935.2
  <font class='color_invite'>邀请 </font>[<a href="invite.php?id=109134">发送</a>]: 2
  <br />
  <font class="color_ratio">分享率：</font> 40.562
  <font class='color_uploaded'>上传量：</font> 7.921 TB
  <font class='color_downloaded'> 下载量：</font> 199.97 GB
  <font class='color_active'>当前活动：</font> <img class="arrowup" alt="Torrents seeding" title="当前做种" src="pic/trans.gif" />63
  <img class="arrowdown" alt="Torrents leeching" title="当前下载" src="pic/trans.gif" />0
  </span>
</td></tr></table></body></html>"#;

    let indexer = Indexer::new(
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(MapFetcher(Mutex::new(HashMap::from([(
            "index".into(),
            Ok(html.into()),
        )])))),
    );
    let detail = indexer.fetch_user_stats_detail(&site).unwrap().unwrap();
    assert_eq!(detail.username.as_deref(), Some("jianxcao"));
    assert_eq!(detail.user_level.as_deref(), Some("EliteUser"));
    assert_eq!(
        detail.uploaded,
        Some((7.921 * 1024_f64.powi(4)).round() as u64)
    );
    assert_eq!(
        detail.downloaded,
        Some((199.97 * 1024_f64.powi(3)).round() as u64)
    );
    assert_eq!(detail.ratio, Some(40.562));
    assert_eq!(detail.bonus, Some(21_627_935.2));
    assert_eq!(detail.seeding, Some(63));
}

#[test]
fn fetch_user_stats_detail_parses_real_world_pt_site_layouts_without_announcement_noise() {
    let bodies = Arc::new(MapFetcher(Mutex::new(HashMap::new())));
    let indexer = Indexer::new(RegistrySnapshot::builtin().unwrap(), bodies.clone());

    // 1. Audiences: JSON stats in data-uploader-stats + announcement noise containing "等级不限".
    let audiences = nexus_site("audiences", "Asia/Shanghai");
    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body>
<a href="logout.php">退出</a>
<span class="site-userbar__name" data-uploader-label="jianxcao" data-uploader-url="userdetails.php?id=19170" data-uploader-badge="(头号玩家)Extreme User" data-uploader-accent="ExtremeUser_Name" data-uploader-stats="[{&quot;label&quot;:&quot;上传量：&quot;,&quot;value&quot;:&quot;80.051 TB&quot;,&quot;tone&quot;:&quot;uploaded&quot;},{&quot;label&quot;:&quot;爆米花：&quot;,&quot;value&quot;:&quot;3,311,843.8&quot;,&quot;tone&quot;:&quot;bonus&quot;},{&quot;label&quot;:&quot;下载量：&quot;,&quot;value&quot;:&quot;2.892 TB&quot;,&quot;tone&quot;:&quot;downloaded&quot;},{&quot;label&quot;:&quot;做种积分：&quot;,&quot;value&quot;:&quot;3,458,051.8&quot;,&quot;tone&quot;:&quot;seeding-bonus&quot;},{&quot;label&quot;:&quot;活跃&quot;,&quot;value&quot;:&quot;↑ 151 / ↓ 0&quot;,&quot;tone&quot;:&quot;active&quot;}]">jianxcao</span>
<div>公告：本次活动等级不限）。 RSS 订阅中心升级</div>
</body></html>"#.into()),
    );
    let aud = indexer
        .fetch_user_stats_detail(&audiences)
        .unwrap()
        .unwrap();
    assert_eq!(aud.username.as_deref(), Some("jianxcao"));
    assert_eq!(aud.user_level.as_deref(), Some("(头号玩家)Extreme User"));
    assert_eq!(
        aud.uploaded,
        Some((80.051 * 1024_f64.powi(4)).round() as u64)
    );
    assert_eq!(
        aud.downloaded,
        Some((2.892 * 1024_f64.powi(4)).round() as u64)
    );
    assert_eq!(aud.bonus, Some(3_311_843.8));
    assert_eq!(aud.seeding, Some(151));
    assert!(
        (aud.ratio.unwrap() - (80.051 * 1024_f64.powi(4) / (2.892 * 1024_f64.powi(4)))).abs()
            < 0.002,
        "ratio={:?}",
        aud.ratio
    );

    // 2. HHanClub: Tailwind layout with #user-info-scroll + SVG img[alt] + announcement noise.
    let hhan = nexus_site("hhanclub", "Asia/Shanghai");
    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body>
<a href="logout.php">退出</a>
<div class="notice">开放用户邀请权限，符合等级要求的用户在此期间邀请好友加入。做种 72 小时</div>
<div><a href="https://hhanclub.net/userdetails.php?id=19771" class='ExtremeUser_Name'><b>jianxcao</b></a></div>
<div id="user-info-scroll">
  <div><img src="icon-ratio.svg" alt="分享率"><div>[分享率]:&nbsp;41.085</div></div>
  <div><img src="icon-bean.svg" alt="憨豆"><a href="mybonus.php"><div>2,307,556</div></a></div>
  <div><img src="icon-user-upload.svg" alt="上传">&nbsp;133.264 TB</div>
  <a href="userdetails.php?id=19771&action=2"><div><img src="icon-now-upload.svg" alt="做种数">&nbsp;336</div></a>
  <div><img src="icon-user-download.svg" alt="下载">&nbsp;3.244 TB</div>
</div>
</body></html>"#.into()),
    );
    let hh = indexer.fetch_user_stats_detail(&hhan).unwrap().unwrap();
    assert_eq!(hh.username.as_deref(), Some("jianxcao"));
    assert_eq!(hh.user_level.as_deref(), Some("ExtremeUser"));
    assert_eq!(
        hh.uploaded,
        Some((133.264 * 1024_f64.powi(4)).round() as u64)
    );
    assert_eq!(
        hh.downloaded,
        Some((3.244 * 1024_f64.powi(4)).round() as u64)
    );
    assert_eq!(hh.ratio, Some(41.085));
    assert_eq!(hh.bonus, Some(2_307_556.0));
    assert_eq!(hh.seeding, Some(336));

    // 3. HDTime: bracketed [使用] after 魔力值 + next-sibling seeding count.
    let hdtime = nexus_site("hdtime", "Asia/Shanghai");
    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body>
<table id="info_block"><tr><td>
  <a href="https://hdtime.org/userdetails.php?id=77278" class='EliteUser_Name'><b>jianxcao</b></a>
  [<a href="logout.php">退出</a>]
  <font class='color_bonus'>魔力值 </font>[<a href="mybonus.php">使用</a>]: 2,606,033.0
  <br />
  <font class="color_ratio">分享率:</font> 30.018
  <font class='color_uploaded'>上传量:</font> 4.695 TB
  <font class='color_downloaded'> 下载量:</font> 160.15 GB
  <font class='color_active'>当前活动:</font> <img class="arrowup" alt="Torrents seeding" title="当前做种" src="pic/trans.gif" />26
  <img class="arrowdown" alt="Torrents leeching" title="当前下载" src="pic/trans.gif" />0
</td></tr></table></body></html>"#.into()),
    );
    let hdt = indexer.fetch_user_stats_detail(&hdtime).unwrap().unwrap();
    assert_eq!(hdt.bonus, Some(2_606_033.0));
    assert_eq!(hdt.seeding, Some(26));
    assert_eq!(hdt.user_level.as_deref(), Some("EliteUser"));

    // 4. PTTime: parenthetical + bracketed bonus annotation + font[title='当前做种'].
    let pttime = nexus_site("pttime", "Asia/Shanghai");
    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body>
<table id="info_block"><tr><td>
  <a href="userdetails.php?id=49935" class='EliteUser_Name'><b>jianxcao</b></a>
  [<a href="logout.php">退出</a>]
  <span class='mr5'><font class="fwb">分享率：</font>4.13</span>
  <span class='mr5'><font class='fwb'>上传：</font>5.13TB</span>
  <span class='mr5'><font class='fwb'> 下载：</font>1.24TB</span>
  <span class='mr5'><font>活动:</font>
    <font title="当前做种" class="fcg">⬆</font>1
    <font title="当前下载" class="fcr">⬇</font>0</span>
  <span class='mr5'><font class="fwb">魔力值(4.25魔力/小时)</font>
    [<a href="mybonus.php" class="fcb">使用&amp;说明</a>]：3236909.0</span>
</td></tr></table></body></html>"#
            .into()),
    );
    let ptt = indexer.fetch_user_stats_detail(&pttime).unwrap().unwrap();
    assert_eq!(ptt.bonus, Some(3_236_909.0));
    assert_eq!(ptt.seeding, Some(1));
    assert_eq!(ptt.ratio, Some(4.13));
    assert_eq!(ptt.user_level.as_deref(), Some("EliteUser"));

    // 5. PTerClub: 猫粮 [使用 | 站免池]: ... + 做种积分 + a[href*='type=seeding'].
    let pter = nexus_site("pterclub", "Asia/Shanghai");
    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body>
<table id="info_block"><tr><td>
  <a href="userdetails.php?id=24020" class='User_Name'><b>jianxcao</b></a>
  [<a href="logout.php">退出</a>]
  <a href="mybonus.php#bonus-sum"><span class="color_bonus">猫粮 </span></a>
  [<a href="mybonus.php">使用</a> | <a href="sitefreepool.php">站免池</a>]: 1,722,042.0
  <br />
  <font class="color_ratio">分享率：</font> 17.553
  <font class='color_uploaded'>上传量：</font> 31.034 TB
  <font class='color_downloaded'>下载量：</font> 1.768 TB
  <span class="color_bonus">做种积分：</span> 1,646,031.0
  <font class='color_active'>当前活动：</font>
  <a href="getusertorrentlist.php?userid=24020&type=seeding">
    <img class="arrowup" alt="Torrents seeding" title="当前做种" src="pic/trans.gif" />
    127</a>
</td></tr></table></body></html>"#
            .into()),
    );
    let ptc = indexer.fetch_user_stats_detail(&pter).unwrap().unwrap();
    assert_eq!(ptc.bonus, Some(1_722_042.0));
    assert_eq!(ptc.seeding, Some(127));
    assert_eq!(ptc.ratio, Some(17.553));
    assert_eq!(ptc.user_level.as_deref(), Some("User"));

    // 6. BTSchool: spaced brackets [ 使用 ]: ...
    let bts = nexus_site("btschool", "Asia/Shanghai");
    bodies.0.lock().insert(
        "index".into(),
        Ok(r#"<html><body>
<table id="info_block"><tr><td>
  <a href="userdetails.php?id=1" class='EliteUser_Name'><b>jianxcao</b></a>
  <a href="logout.php">退出</a>
  魔力值 [ 使用 ]: 2,578,345.0
  分享率: 23.352
  上传量: 4.669 TB
  下载量: 204.75 GB
  当前活动: <img class="arrowup" alt="Torrents seeding" title="当前做种" src="pic/trans.gif" />15
</td></tr></table></body></html>"#
            .into()),
    );
    let bt = indexer.fetch_user_stats_detail(&bts).unwrap().unwrap();
    assert_eq!(bt.bonus, Some(2_578_345.0));
    assert_eq!(bt.seeding, Some(15));
}
