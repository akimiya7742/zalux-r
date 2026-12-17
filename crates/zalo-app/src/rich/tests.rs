//! Test synthetic cho model rich — hình dạng cấu trúc đúng như row thật:
//! content JSON lồng JSON (escape kép), customMsg localization, highLightsV2,
//! bundle_data, ZInstant item + data_url, HTML template với CSS content url
//! và blob `<zinstant-attr-theme>`.

use super::*;
use serde_json::json;

/// Build chuỗi JSON-escape N lớp (`s` bọc trong json!() rồi to_string).
fn escape_once(s: &str) -> String {
    json!(s).to_string()
}

#[test]
fn deep_decode_mo_chuoi_json_long_nhieu_lop() {
    let inner = json!({"customMsg": {"msg": {"vi": "xin chào"}}});
    let layer1 = inner.to_string();
    let layer2 = json!({"params": layer1}).to_string();
    let layer3 = json!({"root": escape_once(&layer2)}).to_string();
    let parsed = parse_jsonish(&layer3).expect("parse được");
    let decoded = deep_decode(&parsed);
    let text = find_key_string(&decoded, &["vi"], 0).expect("tìm thấy msg.vi");
    assert_eq!(text, "xin chào");
}

#[test]
fn rich_from_content_params_double_escaped() {
    // Row thật: `params` là chuỗi JSON, bên trong `customMsg` lại là chuỗi
    // JSON escape lần hai.
    let custom = json!({
        "msg": {"vi": "Cảm ơn bạn đã quan tâm %1$s."},
        "highLightsV2": [{"dpn": "Zalo OA"}],
        "iconUrl": "https://cdn.zadn.vn/icon.png"
    })
    .to_string();
    let params = json!({ "customMsg": custom }).to_string();
    let content = json!({ "action": "oa.follow", "params": params }).to_string();
    // Escape toàn bộ content thêm một lớp → tổng cộng 3 lớp lồng.
    let content = escape_once(&content);

    let rich = rich_from_content("chat.webcontent", &content).expect("decodable");
    let RichBlock::Paragraph(p) = &rich.blocks[0] else {
        panic!("phải có paragraph: {:?}", rich.blocks);
    };
    assert_eq!(p.plain(), "Cảm ơn bạn đã quan tâm Zalo OA.");
    assert!(p.0.iter().any(|s| s.bold && s.text == "Zalo OA"));
    assert_eq!(
        rich.oa.as_ref().expect("iconUrl vào oa.icons").icons,
        vec!["https://cdn.zadn.vn/icon.png".to_string()]
    );
    assert_ne!(rich.source, RichSource::ZinstantHtml);
}

#[test]
fn rich_maincontent_fallback_text_replaced_by_description() {
    // Payload thật (ZInstant templateId=16471): customMsg.msg chỉ là dòng fallback
    // "Bạn có một tin nhắn mới", nội dung thật nằm ở bundle_data.mainContent.description.
    let bundle_data = json!({
        "mainContent": {
            "imgUrl": "https://cdn.zadn.vn/banner.jpg",
            "title": "Chăm sóc khách hàng",
            "description": "Chào mừng Quý khách đã đến với kênh hỗ trợ. Vui lòng để lại yêu cầu.",
            "buttons": []
        },
        "buttons": []
    })
    .to_string();
    let item = json!({
        "zinstantdata_id": "templateId=16471",
        "data_type": 2,
        "bundle_data": bundle_data,
        "data_url": "https://zinst-stc.zadn.vn/static/4e/16471/x/abc"
    });
    let custom = json!({
        "msg": {"vi": "Bạn có một tin nhắn mới", "en": "You have a new message"},
        "highLightsV2": []
    });
    let params = json!({ "item": item, "customMsg": custom }).to_string();
    let content = json!({
        "title": "", "description": "", "href": "", "thumb": "", "action": "",
        "params": params
    })
    .to_string();

    let rich = rich_from_content("chat.webcontent", &content).expect("decodable");
    let plain: String = rich
        .blocks
        .iter()
        .map(|b| match b {
            RichBlock::Paragraph(i) | RichBlock::Heading(i) => i.plain().to_string(),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        plain.contains("Chào mừng Quý khách"),
        "phải hiện mô tả thật, được: {plain}"
    );
    assert!(
        !plain.contains("Bạn có một tin nhắn mới"),
        "không lặp dòng fallback: {plain}"
    );
    assert_eq!(rich.title, "Chăm sóc khách hàng");
    assert_eq!(rich.banner, "https://cdn.zadn.vn/banner.jpg");
    // Đã có thân nội dung thật: không để HTML data_url ghi đè bằng vỏ template trống.
    assert!(rich.data_url.is_empty(), "data_url phải được xoá: {}", rich.data_url);
}

#[test]
fn rich_from_content_actionlist_highlights() {
    // Notice nhóm/webchat: msginfo.actionlist + highLightsV2.
    let content = json!({
        "action": "msginfo.actionlist",
        "params": {
            "msg": {"vi": "%1$s đã ghim tin nhắn %2$s."},
            "highLightsV2": [{"dpn": "An"}, {"dpn": "Họp 9:00"}]
        }
    })
    .to_string();
    let rich = rich_from_content("webchat", &content).expect("decodable");
    assert_eq!(rich.source, RichSource::ActionText);
    let RichBlock::Paragraph(p) = &rich.blocks[0] else {
        panic!("sai block: {:?}", rich.blocks);
    };
    assert_eq!(p.plain(), "An đã ghim tin nhắn Họp 9:00.");
    // Segment highlight mang bold, literal không.
    let bold: Vec<&str> = p.0.iter().filter(|s| s.bold).map(|s| s.text.as_str()).collect();
    assert_eq!(bold, vec!["An", "Họp 9:00"]);
    // Action-list không được biến title/description gốc thành card.
    assert!(rich.cards.is_empty());
}

#[test]
fn rich_from_content_actionlist_giu_index_highlights_rong() {
    let content = json!({
        "action": "msginfo.actionlist",
        "params": {
            "msg": {"en": "%1$s nhắc %2$s lúc %3$s"},
            "highLightsV2": [{}, {"dpn": "Bin"}, {"dpn": "9:00"}]
        }
    })
    .to_string();
    let rich = rich_from_content("webchat", &content).expect("decodable");
    let RichBlock::Paragraph(p) = &rich.blocks[0] else {
        panic!("sai block");
    };
    assert_eq!(p.plain(), "nhắc Bin lúc 9:00");
}

#[test]
fn rich_from_content_zinstant_template_id() {
    // Row ZInstant: params.item (data_url) + bundle_data escape, không customMsg.
    let item = json!({
        "zinstantdata_id": "8923",
        "data_url": "https://w.zalonydn.com/zinstant/data/8923?data=html",
        "type": 1
    })
    .to_string();
    let bundle = json!({
        "broadcastId": "187450",
        "icons": ["https://cdn.zadn.vn/oa.png", "javascript:alert(1)"],
        "showReaction": 1,
        "type": "multi",
        "templateId": "tpl-77"
    })
    .to_string();
    let params = json!({ "item": item, "bundle_data": bundle }).to_string();
    let content = json!({ "action": "zinstant", "params": params }).to_string();

    let rich = rich_from_content("chat.webcontent.v2", &content).expect("decodable");
    assert_eq!(rich.source, RichSource::ZinstantLocal);
    assert_eq!(
        rich.data_url,
        "https://w.zalonydn.com/zinstant/data/8923?data=html"
    );
    let oa = rich.oa.clone().expect("có oa info");
    assert_eq!(oa.broadcast_id, "187450");
    assert_eq!(oa.icons, vec!["https://cdn.zadn.vn/oa.png".to_string()]);
    assert!(oa.show_reaction);
    assert_eq!(oa.template_kind, "multi");
    assert_eq!(oa.template_id, "tpl-77");
    // Chưa hydrate → vẫn có nhãn fallback, không "[Tin nhắn]".
    assert_eq!(rich.title, "Thẻ Zalo");
}

#[test]
fn rich_from_content_custommsg_en_my_fallback() {
    let content = json!({
        "params": {"customMsg": {"msg": {"my": "Min ne lay %1$s", "en": "You got %1$s"}},
                   "highLightsV2": [{"dpn": "50K"}]}
    })
    .to_string();
    // vi thiếu → en thắng trước my.
    let rich = rich_from_content("chat.webcontent", &content).expect("decodable");
    let RichBlock::Paragraph(p) = &rich.blocks[0] else {
        panic!("sai block");
    };
    assert_eq!(p.plain(), "You got 50K");

    let only_my = json!({"params": {"customMsg": {"msg": {"my": "Xin chao"}}}}).to_string();
    let rich = rich_from_content("chat.webcontent", &only_my).expect("decodable my");
    let RichBlock::Paragraph(p) = &rich.blocks[0] else {
        panic!("sai block");
    };
    assert_eq!(p.plain(), "Xin chao");
}

#[test]
fn rich_from_content_khong_bia_text_khi_garbage() {
    // Content chuỗi trần → không phải rich.
    assert!(rich_from_content("webchat", "hello anh").is_none());
    // Object rỗng, không decodable → None (giữ fallback "[Tin nhắn]").
    assert!(rich_from_content("webchat", "{}").is_none());
    assert!(rich_from_content("chat.webcontent", r#"{"action":"x"}"#).is_none());
}

#[test]
fn fill_spans_hai_dinh_dang_placeholder() {
    let args = vec![
        RichArg {
            text: "An".into(),
            bold: true,
        },
        RichArg {
            text: "hợp đồng".into(),
            bold: false,
        },
    ];
    let spans = fill_spans("$1$s gửi %2$s cho bạn", &args);
    let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(joined, "An gửi hợp đồng cho bạn");
    assert!(spans[0].bold);
    assert!(!spans[1].bold);
    // Thiếu tham số → placeholder biến mất, không sót `$9$s`.
    let spans = fill_spans("ok $9$s nhé", &args);
    let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(joined.trim(), "ok nhé");
}

#[test]
fn sanitize_url_chi_http_https() {
    assert_eq!(sanitize_url("HTTPS://OA.ZALO.ME/x"), Some("https://oa.zalo.me/x".into()));
    assert_eq!(
        sanitize_url("https://zadn.vn/a?b=1&c=2"),
        Some("https://zadn.vn/a?b=1&c=2".into())
    );
    for bad in [
        "",
        "   ",
        "javascript:alert(1)",
        "data:text/html,<script>",
        "ftp://x/y.jpg",
        "/relative/path.png",
        "//protocol-relative",
        "http://",
        "file:///etc/passwd",
        "https://exa mple.com/x", // space trong host
        "https://exa\tmple.com",  // control char
    ] {
        assert_eq!(sanitize_url(bad), None, "phải loại: {bad:?}");
    }
}

// ---------------------------------------------------------------------------
// HTML ZInstant
// ---------------------------------------------------------------------------

/// HTML template ZInstant đúng hình dạng đã xác minh trên data_url thật.
fn sample_template() -> &'static str {
    r#"<!DOCTYPE html><html><head><meta charset="utf-8"><style type="text/css">
    .banner { background: url(https://cdn.zadn.vn/bg.png) no-repeat center; }
    .message::before { content: url(https://cdn.zadn.vn/banner-large.jpg); }
    .message--theme-dark::before { content:url("https://cdn.zadn.vn/banner-dark.jpg"); }
    .btn { color: #fff; }
    </style></head><body>
    <div class="content">
      <p class="message">Chào <b>bạn</b>! Ưu đãi <b>50%</b> cho đơn đầu.</p>
      <span class="btn" data-clickable="true" data-click-action="openUrl"
            data-click-data="https://shop.zadn.vn/deal?id=1&amp;t=2">Mua ngay</span>
      <img src="https://cdn.zadn.vn/photo.jpg" alt="minh hoa">
      <a href="https://oa.zalo.me/help">Trợ giúp</a>
      <ul><li>Một</li><li>hai</li></ul>
    </div>
    </body></html>"#
}

#[test]
fn parse_zinstant_html_banner_tu_css_content_url() {
    let html = parse_zinstant_html(sample_template());
    // `content:` thắng `background:`; biến thể dark giữ riêng.
    assert_eq!(html.banner, "https://cdn.zadn.vn/banner-large.jpg");
    assert_eq!(
        html.banner_dark.as_deref(),
        Some("https://cdn.zadn.vn/banner-dark.jpg")
    );
}

#[test]
fn parse_zinstant_html_text_and_inline_bold() {
    let html = parse_zinstant_html(sample_template());
    let RichBlock::Paragraph(p) = &html.blocks[0] else {
        panic!("block đầu phải paragraph: {:?}", html.blocks);
    };
    assert_eq!(p.plain(), "Chào bạn! Ưu đãi 50% cho đơn đầu.");
    assert_eq!(p.0[0].text, "Chào ");
    assert_eq!(p.0[1].text, "bạn");
    assert!(p.0[1].bold);
    assert_eq!(html.description, "Chào bạn! Ưu đãi 50% cho đơn đầu.");
}

#[test]
fn parse_zinstant_html_nutbam_data_click_attrs() {
    let html = parse_zinstant_html(sample_template());
    let btn = html
        .blocks
        .iter()
        .find_map(|b| match b {
            RichBlock::Button { label, url, action } if label == "Mua ngay" => {
                Some((url.clone(), action.clone()))
            }
            _ => None,
        })
        .expect("phải có nút Mua ngay");
    assert_eq!(btn.0, "https://shop.zadn.vn/deal?id=1&t=2".to_string());
    assert_eq!(btn.1, "openUrl");
    // `&amp;` trong attribute phải decode trước khi sanitize.
    assert!(!btn.0.contains("&amp;"), "entity sót lại: {}", btn.0);
    // Ảnh và link thường.
    assert!(html.blocks.iter().any(|b| matches!(
        b,
        RichBlock::Image { url, alt } if url == "https://cdn.zadn.vn/photo.jpg" && alt == "minh hoa"
    )));
    assert!(html.links.iter().any(|l| l.url == "https://oa.zalo.me/help" && l.label == "Trợ giúp"));
    assert!(html.blocks.iter().any(|b| matches!(b, RichBlock::List(items) if items.len() == 2)));
}

#[test]
fn parse_zinstant_html_blob_zinstant_attr_theme() {
    // Buttons + theme nằm trong JSON blob escape (data-click-data lồng JSON).
    let html = r#"<div class="zin">
        <p class="message">Nhắn tin để nhận <b>quà</b></p>
        <zinstant-attr-theme>{"theme":{"light":{"banner":"https://cdn.zadn.vn/t-light.jpg"},
        "dark":{"banner":"https://cdn.zadn.vn/t-dark.jpg"}},
        "buttons":[{"label":"Xem chi tiết","data-click-action":"openUrl",
        "data-click-data":"{\"url\":\"https://shop.zadn.vn/detail?id=9\"}"}]}</zinstant-attr-theme>
    </div>"#;
    let out = parse_zinstant_html(html);
    assert_eq!(out.banner, "https://cdn.zadn.vn/t-light.jpg");
    assert_eq!(out.banner_dark.as_deref(), Some("https://cdn.zadn.vn/t-dark.jpg"));
    let btn = out
        .blocks
        .iter()
        .find_map(|b| match b {
            RichBlock::Button { label, url, action } => Some((label.clone(), url.clone(), action.clone())),
            _ => None,
        })
        .expect("blob phải sinh ra button");
    assert_eq!(btn.0, "Xem chi tiết");
    // data-click-data là JSON escape → phải unwrap ra url thật.
    assert_eq!(btn.1, "https://shop.zadn.vn/detail?id=9");
    assert_eq!(btn.2, "openUrl");
}

#[test]
fn parse_zinstant_html_khong_panic_voi_html_hong() {
    let nest = "<h1><h2><p>".repeat(50);
    let cases = [
        "",
        "<div",
        "<p title=abc>x",
        "a < b > c",
        "<b><i>x</p></b>",
        "<<tag>>",
        "</>",
        "<!-- chưa đóng",
        "<style>.a{content:url(",
        "<img src=\"hở quote",
        "<a href='https://x'",
        "&&&unknown; &amp;lt; &#not;",
        "<zinstant-attr-theme>{\"broken\":",
        "<zinstant-attr-theme>không phải json</zinstant-attr-theme>",
        nest.as_str(),
        "🎉 unicode <b>đậm</b> &#77;&#x4E;2;",
        "<button data-click-data=\"\"",
    ];
    for src in cases {
        let _ = parse_zinstant_html(src); // không panic là chính
    }
    // Script không được rò rỉ thành text.
    let out = parse_zinstant_html("<script>var x='<p>';</script><p>ok</p>");
    assert_eq!(out.blocks.len(), 1);
    assert_eq!(out.description, "ok");
}

#[test]
fn parse_zinstant_html_nghieng_i_va_em() {
    let html = r#"<p>Điều <i>nghiêng</i> và <em>nhấn</em> thường <b>và đậm</b></p>"#;
    let out = parse_zinstant_html(html);
    let RichBlock::Paragraph(p) = &out.blocks[0] else {
        panic!("phải là paragraph: {:?}", out.blocks);
    };
    assert_eq!(p.plain(), "Điều nghiêng và nhấn thường và đậm");
    let italic: Vec<&str> = p
        .0
        .iter()
        .filter(|s| s.italic && !s.bold)
        .map(|s| s.text.as_str())
        .collect();
    assert_eq!(italic, vec!["nghiêng", "nhấn"]);
    assert!(p.0.iter().any(|s| s.bold && !s.italic && s.text == "và đậm"));
    // Span thường không nhúng italic.
    assert!(p.0.iter().any(|s| !s.bold && !s.italic && s.text.contains("thường")));
}

#[test]
fn parse_zinstant_html_loai_url_khong_http() {
    let html = r#"<div>
        <img src="javascript:alert(1)" alt="x">
        <img src="/relative.png">
        <img src="https://cdn.zadn.vn/ok.png" alt="ok">
        <a href="ftp://x/y">ftp</a>
        <a href="data:text/html,<b>">data</a>
        <a href="https://x.vn/z">z</a>
        <span class="btn" data-click-data="javascript:evil()" data-click-action="go">Bấm</span>
    </div>"#;
    let out = parse_zinstant_html(html);
    let images: Vec<&str> = out
        .blocks
        .iter()
        .filter_map(|b| match b {
            RichBlock::Image { url, .. } => Some(url.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(images, vec!["https://cdn.zadn.vn/ok.png"]);
    assert_eq!(out.links.len(), 1);
    assert_eq!(out.links[0].url, "https://x.vn/z");
    // Nút vẫn giữ label/action nhưng URL độc hại bị bỏ.
    let btn = out
        .blocks
        .iter()
        .find_map(|b| match b {
            RichBlock::Button { label, url, action } => Some((label.clone(), url.clone(), action.clone())),
            _ => None,
        })
        .expect("còn nút");
    assert_eq!(btn.0, "Bấm");
    assert_eq!(btn.1, "");
    assert_eq!(btn.2, "go");
}

#[test]
fn parse_zinstant_payload_json_meta_attrs_escape() {
    // data_url trả JSON: meta là chuỗi JSON lồng, html chứa markup.
    let body = json!({
        "meta": json!({"actionList":[{"name":"Nhận quà","url":"https://go.zadn.vn/gift"}],"broadcastId":"99"}).to_string(),
        "html": "<p class=\"message\">Nhắn <b>quan tâm</b> để nhận quà</p>"
    })
    .to_string();
    let out = parse_zinstant_payload(&body);
    assert!(out.blocks.iter().any(|b| matches!(b, RichBlock::Paragraph(p) if p.plain() == "Nhắn quan tâm để nhận quà")));
    assert!(out.blocks.iter().any(|b| matches!(
        b,
        RichBlock::Button { label, url, .. } if label == "Nhận quà" && url == "https://go.zadn.vn/gift"
    )));
}

#[test]
fn merge_zinstant_giu_fallback_cuc_bo() {
    let local = RichMessage {
        title: "Khuyến mãi".into(),
        subtitle: "Mô tả từ bundle_data".into(),
        blocks: vec![
            RichBlock::Paragraph(RichInline::from_text("Nhắn quan tâm")),
            RichBlock::Button {
                label: "Xem".into(),
                url: "https://x.vn/1".into(),
                action: "openUrl".into(),
            },
        ],
        data_url: "https://x.vn/data?data=html".into(),
        source: RichSource::ZinstantLocal,
        ..Default::default()
    };
    let html = ZinstantHtml {
        banner: "https://cdn/banner.jpg".into(),
        banner_dark: Some("https://cdn/banner-d.jpg".into()),
        blocks: vec![
            RichBlock::Paragraph(RichInline::from_text("Nội dung template")),
            RichBlock::Button {
                label: "Xem".into(),
                url: "https://x.vn/1".into(),
                action: "openUrl".into(),
            },
        ],
        links: vec![RichLink {
            label: "help".into(),
            url: "https://x.vn/help".into(),
        }],
        ..Default::default()
    };
    let merged = merge_zinstant(&local, &html);
    // Title/subtitle cục bộ thắng; banner từ HTML.
    assert_eq!(merged.title, "Khuyến mãi");
    assert_eq!(merged.subtitle, "Mô tả từ bundle_data");
    assert_eq!(merged.banner, "https://cdn/banner.jpg");
    assert_eq!(merged.banner_dark.as_deref(), Some("https://cdn/banner-d.jpg"));
    assert_eq!(merged.source, RichSource::ZinstantHtml);
    // Body từ template; button trùng gộp một lần; paragraph cục bộ vẫn giữ.
    let paras: Vec<String> = merged
        .blocks
        .iter()
        .filter_map(|b| match b {
            RichBlock::Paragraph(p) => Some(p.plain()),
            _ => None,
        })
        .collect();
    assert!(paras.contains(&"Nhắn quan tâm".to_string()));
    assert!(paras.contains(&"Nội dung template".to_string()));
    let btns = merged
        .blocks
        .iter()
        .filter(|b| matches!(b, RichBlock::Button { .. }))
        .count();
    assert_eq!(btns, 1);
    assert_eq!(merged.links.len(), 1);
}

#[test]
fn cache_sidecar_roundtrip() {
    let dir = std::env::temp_dir().join(format!("zalux-rich-test-{}", std::process::id()));
    let url = "https://w.zalonydn.com/zinstant/data/1?data=html";
    assert_eq!(
        cache_path_for(&dir, url).file_name().unwrap().to_string_lossy(),
        format!("{:x}.json", md5::compute(url.as_bytes()))
    );
    write_cached(&dir, url, "<p>xin chao</p>");
    assert_eq!(
        read_cached(&dir, url, 60).as_deref(),
        Some("<p>xin chao</p>")
    );
    // File bị ghi URL khác vào đúng path (va chạm md5/hỏng sidecar) → reject.
    let foreign = json!({"url": "https://khac.vn/", "fetched_at": now_secs(), "body": "x"});
    std::fs::write(cache_path_for(&dir, url), foreign.to_string()).unwrap();
    assert_eq!(read_cached(&dir, url, 60), None);
    // Bản quá cũ: hết TTL thì miss, nhưng `stale_or_err` (u64::MAX) vẫn dùng.
    let stale = json!({"url": url, "fetched_at": 1u64, "body": "<p>ban cu</p>"});
    std::fs::write(cache_path_for(&dir, url), stale.to_string()).unwrap();
    assert_eq!(read_cached(&dir, url, 60), None);
    assert_eq!(
        read_cached(&dir, url, u64::MAX).as_deref(),
        Some("<p>ban cu</p>")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hydrate_loi_mang_bao_err_giu_fallback() {
    let mut local = RichMessage {
        title: "Thẻ Zalo".into(),
        data_url: "https://127.0.0.1:9/missing?data=html".into(),
        source: RichSource::ZinstantLocal,
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("zalux-rich-hydrate-{}", std::process::id()));
    let out = hydrate(&local, &dir).await;
    assert!(out.is_err(), "fetch lỗi phải trả Err để UI tắt nhãn chờ");
    assert!(out.err().unwrap().contains("fetch lỗi"), "lỗi phải từ fetch");
    assert_eq!(local.source, RichSource::ZinstantLocal, "local không đổi");
    // Không có data_url → no-op tức thì, Ok nguyên bản.
    local.data_url.clear();
    assert_eq!(hydrate(&local, &dir).await.expect("no-op Ok"), local);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_html_attribute_edge_cases() {
    let nodes = parse_html(r#"<img src="a.png" data-x='b' disabled>"#);
    let HN::El(el) = &nodes[0] else {
        panic!("phải có img");
    };
    assert_eq!(el.tag, "img");
    assert_eq!(el.attr("src"), Some("a.png"));
    assert_eq!(el.attr("data-x"), Some("b"));
    assert!(el.attrs.iter().any(|(k, _)| k == "disabled"));
}

#[test]
fn decode_entities_co_ban() {
    assert_eq!(decode_entities("a&amp;b"), "a&b");
    assert_eq!(decode_entities("&lt;tag&gt;"), "<tag>");
    assert_eq!(decode_entities("&#65;&#x42;&nbsp;"), "AB ");
    assert_eq!(decode_entities("&nope;"), "&nope;");
}

// ---------------------------------------------------------------------------
// Fallback ảnh thiếu + banner theo theme
// ---------------------------------------------------------------------------

#[test]
fn fallback_image_lay_anh_block_dau_tien() {
    let blocks = vec![
        RichBlock::Paragraph(RichInline::from_text("không phải ảnh")),
        RichBlock::Image {
            url: "https://cdn.zadn.vn/one.jpg".into(),
            alt: "một".into(),
        },
        RichBlock::Image {
            url: "https://cdn.zadn.vn/two.jpg".into(),
            alt: String::new(),
        },
    ];
    assert_eq!(
        fallback_image(&blocks).as_deref(),
        Some("https://cdn.zadn.vn/one.jpg")
    );
    // Không có ảnh nào → None → UI render fallback sạch (ẩn banner).
    assert_eq!(fallback_image(&[RichBlock::Heading(RichInline::from_text("a"))]), None);
    assert_eq!(fallback_image(&[]), None);
    // URL rỗng trong Image block không được chọn.
    let empty_img = vec![RichBlock::Image {
        url: String::new(),
        alt: "x".into(),
    }];
    assert_eq!(fallback_image(&empty_img), None);
}

#[test]
fn banner_theo_theme_dung_bien_the_dark() {
    // Dark shell → ưu tiên biến thể dark; thiếu biến thể → banner thường.
    assert_eq!(
        banner_for_theme(
            "https://cdn.zadn.vn/light.jpg",
            Some("https://cdn.zadn.vn/dark.jpg".into()),
            true
        ),
        "https://cdn.zadn.vn/dark.jpg"
    );
    assert_eq!(
        banner_for_theme("https://cdn.zadn.vn/light.jpg", None, true),
        "https://cdn.zadn.vn/light.jpg"
    );
    // Theme sáng (nếu sau này có) → luôn banner thường.
    assert_eq!(
        banner_for_theme(
            "https://cdn.zadn.vn/light.jpg",
            Some("https://cdn.zadn.vn/dark.jpg".into()),
            false
        ),
        "https://cdn.zadn.vn/light.jpg"
    );
    // Biến thể dark chỉ là chuỗi trống → coi như không có.
    assert_eq!(
        banner_for_theme("light.jpg", Some("  ".into()), true),
        "light.jpg"
    );
}

#[test]
fn parse_zinstant_html_anh_boc_trong_link_khong_mat() {
    // Mẫu template phổ biến: banner/ảnh quảng cáo bọc trong <a> click được.
    let html = r#"<div>
        <a href="https://shop.zadn.vn/km"><img src="https://cdn.zadn.vn/km.jpg" alt="khuyen mai"></a>
        <p>Chi tiết <a href="https://oa.zalo.me/h">tại đây</a></p>
    </div>"#;
    let out = parse_zinstant_html(html);
    assert!(
        out.blocks.iter().any(|b| matches!(
            b,
            RichBlock::Image { url, alt } if url == "https://cdn.zadn.vn/km.jpg" && alt == "khuyen mai"
        )),
        "ảnh trong link bị mất: {:?}",
        out.blocks
    );
    assert!(out.links.iter().any(|l| l.url == "https://shop.zadn.vn/km"));
    assert!(out.links.iter().any(|l| l.url == "https://oa.zalo.me/h" && l.label == "tại đây"));
    // Text trong đoạn văn vẫn nguyên (link text nằm trong paragraph inline).
    assert!(
        out.blocks.iter().any(|b| matches!(b, RichBlock::Paragraph(p) if p.plain().contains("Chi tiết")))
    );
}

#[test]
fn merge_zinstant_bo_paragraph_local_trung_template() {
    // customMsg là bản text trần của template → sau hydrate chỉ giữ bản đầy đủ.
    let local = RichMessage {
        blocks: vec![
            RichBlock::Paragraph(RichInline::from_text("Chào bạn! Ưu đãi 50% cho đơn đầu.")),
            RichBlock::Paragraph(RichInline::from_text("Điều kiện áp dụng riêng.")),
        ],
        data_url: "https://x.vn/data?data=html".into(),
        source: RichSource::ZinstantLocal,
        ..Default::default()
    };
    let html = ZinstantHtml {
        blocks: vec![RichBlock::Paragraph(RichInline::from_text(
            "Chào bạn! Ưu đãi 50% cho đơn đầu.",
        ))],
        ..Default::default()
    };
    let merged = merge_zinstant(&local, &html);
    let paras: Vec<String> = merged
        .blocks
        .iter()
        .filter_map(|b| match b {
            RichBlock::Paragraph(p) => Some(p.plain()),
            _ => None,
        })
        .collect();
    // Bản trùng (chênh hoa/thường/khoảng trắng) bị bỏ; bản khác nội dung giữ.
    // Thứ tự: block local còn lại trước, template sau (hành vi cũ).
    assert_eq!(paras, vec!["Điều kiện áp dụng riêng.".to_string(), "Chào bạn! Ưu đãi 50% cho đơn đầu.".to_string()]);
}

#[test]
fn merge_zinstant_banner_404_giu_banner_local_khi_template_trong() {
    // data_url trả JSON không chứa banner → banner local (bundle_data) giữ nguyên.
    let local = RichMessage {
        banner: "https://cdn.zadn.vn/bundle-banner.jpg".into(),
        blocks: vec![RichBlock::Paragraph(RichInline::from_text("text"))],
        data_url: "https://x.vn/data?data=html".into(),
        source: RichSource::ZinstantLocal,
        ..Default::default()
    };
    let html = ZinstantHtml {
        blocks: vec![RichBlock::Paragraph(RichInline::from_text("text template"))],
        ..Default::default()
    };
    let merged = merge_zinstant(&local, &html);
    assert_eq!(merged.banner, "https://cdn.zadn.vn/bundle-banner.jpg");
}

#[test]
fn bundle_cta_background_icon_click_data_co_anh_huong() {
    // bundle_data có cta (object), background (banner candidate), icon,
    // item.clickData (JSON escape chứa url) → tất cả phải được dùng.
    let item = json!({
        "data_url": "https://w.zalonydn.com/zinstant/data/1?data=html",
        "clickData": "{\"url\":\"https://shop.zadn.vn/item\"}"
    })
    .to_string();
    let bundle = json!({
        "broadcastId": "55",
        "background": "https://cdn.zadn.vn/bg-card.jpg",
        "icon": "https://cdn.zadn.vn/oa-ic.png",
        "cta": {"label": "Nhận ưu đãi", "url": "https://go.zadn.vn/ct"},
        "type": "single"
    })
    .to_string();
    let params = json!({ "item": item, "bundle_data": bundle }).to_string();
    let content = json!({ "action": "zinstant", "params": params }).to_string();

    let rich = rich_from_content("chat.webcontent.v2", &content).expect("decodable");
    // background → banner.
    assert_eq!(rich.banner, "https://cdn.zadn.vn/bg-card.jpg");
    // icon (bundle) + iconUrl (customMsg) cùng vào oa.icons.
    let oa = rich.oa.clone().expect("có oa");
    assert!(oa.icons.contains(&"https://cdn.zadn.vn/oa-ic.png".to_string()));
    // cta → Button block với url đã tách.
    assert!(rich.blocks.iter().any(|b| matches!(
        b,
        RichBlock::Button { label, url, .. }
            if label == "Nhận ưu đãi" && url == "https://go.zadn.vn/ct"
    )));
    // item.clickData → url chính của card/link (mở được).
    assert!(
        rich.cards.iter().any(|c| c.url == "https://shop.zadn.vn/item")
            || rich.links.iter().any(|l| l.url == "https://shop.zadn.vn/item"),
        "clickData phải tạo điểm mở: cards={:?} links={:?}",
        rich.cards,
        rich.links
    );
}

#[test]
fn icon_only_oa_khong_renderable_ui_roi_bubble_text() {
    // Thẻ quảng cáo cuya metadata OA chỉ có icon/broadcastId (nội dung nằm
    // hết trong ZInstant HTML, data_url thất lạc): model vẫn Some nhưng
    // KHÔNG renderable — UI phải rơi bubble text thay vì khung icon trống
    // ("broken HTML box").
    let bundle = json!({
        "broadcastId": "77",
        "icon": "https://cdn.zadn.vn/oa-ic.png",
        "type": "single"
    })
    .to_string();
    let params = json!({ "bundle_data": bundle }).to_string();
    let content = json!({ "action": "zinstant", "params": params }).to_string();

    let rich = rich_from_content("chat.webcontent.v2", &content).expect("vẫn decodable (có oa)");
    assert!(rich.oa.is_some(), "metadata OA phải được giữ cho hydrate/log");
    assert!(!rich.renderable(), "icon-only không đủ hiển thị rich card");
    // Đối chiếu: có banner/text thì renderable.
    let with_banner = RichMessage {
        oa: rich.oa.clone(),
        banner: "https://cdn.zadn.vn/bg.jpg".into(),
        ..Default::default()
    };
    assert!(with_banner.renderable());
    // ZInstant có data_url: dù chưa hydrate, UI phải render (loading + fallback).
    let zinstant = RichMessage {
        data_url: "https://w.zalonydn.com/zinstant/data/1?data=html".into(),
        ..Default::default()
    };
    assert!(zinstant.renderable());
    // Model hoàn toàn rỗng → không renderable.
    assert!(!RichMessage::default().renderable());
}

#[test]
fn content_leading_whitespace_va_escape_kep_van_decode_duoc() {
    // Gate cũ `starts_with('{')` bỏ: content thụt khoảng trắng hoặc là chuỗi
    // JSON escape kép (dạng `"\"{...}\""`) vẫn phải dựng rich được.
    let inner = json!({
        "title": "Khuyến mãi 12.12",
        "description": "Giảm đến 50%",
        "href": "https://shop.zadn.vn/sale"
    })
    .to_string();
    let double_escaped = escape_once(&inner);
    let rich = rich_from_content("webchat", &double_escaped).expect("escape kép phải decode");
    assert_eq!(rich.title, "Khuyến mãi 12.12");
    assert_eq!(rich.subtitle, "Giảm đến 50%");
    assert!(rich.cards.iter().any(|c| c.url == "https://shop.zadn.vn/sale"));

    // Whitespace đầu.
    let spaced = format!("  {inner}");
    let rich = rich_from_content("chat.webcontent", &spaced).expect("whitespace vẫn decode");
    assert_eq!(rich.title, "Khuyến mãi 12.12");

    // Text trần (không JSON) → None, UI giữ bubble text.
    assert!(rich_from_content("webchat", "xin chào bạn").is_none());
}

#[test]
fn reminder_action_label_v2_va_flatbuffers_zinstant_decode() {
    // 1. Nút nhắc hẹn có `actionLabel` / `actionLabelv2.vi` phải ưu tiên nhãn tiếng Việt thay vì `action.open.calendar.event`.
    let content = json!({
        "title": "Dô La tạo nhắc hẹn mới probe nhac hen",
        "actions": [
            {
                "actionType": "action.open.calendar.event",
                "actionLabel": "Xem",
                "actionLabelv2": { "vi": "Xem chi tiết", "en": "View" }
            },
            {
                "actionType": "action.group.create.reminder",
                "actionLabelv2": { "vi": "Tạo mới", "en": "Create" }
            }
        ]
    })
    .to_string();
    let rich = rich_from_content("chat.zinstant", &content).expect("reminder decodable");
    assert!(
        rich.blocks.iter().any(|b| matches!(
            b,
            RichBlock::Button { label, action, .. }
                if label == "Xem" && action == "action.open.calendar.event"
        )),
        "nút nhắc hẹn phải hiển thị nhãn actionLabel: {:?}",
        rich.blocks
    );
    assert!(
        rich.blocks.iter().any(|b| matches!(
            b,
            RichBlock::Button { label, action, .. }
                if label == "Tạo mới" && action == "action.group.create.reminder"
        )),
        "nút nhắc hẹn phải hiển thị nhãn actionLabelv2.vi: {:?}",
        rich.blocks
    );

    // 2. Payload FlatBuffers zStyle giả lập có banner PNG + text tiếng Việt + CTA URL.
    let mut fb = Vec::new();
    let push_fb_str = |buf: &mut Vec<u8>, s: &str| {
        buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
    };
    fb.extend_from_slice(&[0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    push_fb_str(&mut fb, "https://res-zalo.zadn.vn/upload/media/2026/12/3/banner_zstyle.png");
    push_fb_str(&mut fb, "Quà lớn nhất năm: Chỉ 9K dùng zStyle thả ga suốt 2 tháng!");
    push_fb_str(&mut fb, "https://zalo.me/s/zstyle/promo");
    let decoded = decode_zinstant_bytes(&fb).expect("flatbuffers zinstant");
    assert!(decoded.contains("banner_zstyle.png"));
    assert!(decoded.contains("Chỉ 9K dùng zStyle"));
    assert!(decoded.contains("https://zalo.me/s/zstyle/promo"));

    // 3. Thẻ Nhắc hẹn `chat.ecard` type="8" + `action.open.reminder` TUYỆT ĐỐI không thành thẻ chào mừng.
    let rem_ecard = json!({
        "title": "⏰ Nhớ làm",
        "description": "Thứ Bảy, 5 tháng 12 lúc 11:55",
        "href": "https://res-zalo.zadn.vn/upload/media/2018/8/3/reminder_2_1533262255293_116971.png",
        "action": "show.profile",
        "type": "8",
        "params": "{\"actions\":[{\"name\":\"\",\"actionId\":\"action.open.reminder\"}]}"
    })
    .to_string();
    let rem_rich = rich_from_content("chat.ecard", &rem_ecard).expect("reminder ecard decodable");
    assert!(rem_rich.greeting.is_none(), "nhắc hẹn không được rơi vào GreetingEcard");
    assert!(rem_rich.banner.is_empty(), "icon reminder nhỏ không được phóng làm banner");

    // 4. FlatBuffers Thời tiết phải loại sạch JSON `[{"hours":"6-17"}]` và JS `const PROVINCE_ID = "29";`.
    let mut wfb = Vec::new();
    wfb.extend_from_slice(&[0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    push_fb_str(&mut wfb, r#"[{"hours":"6-17"}]"#);
    push_fb_str(&mut wfb, r#"const PROVINCE_ID = "29";"#);
    push_fb_str(&mut wfb, "Chúc một ngày tốt lành, thời tiết TP. Hồ Chí Minh hôm nay: Mây rải rác.");
    push_fb_str(&mut wfb, "https://res-zalo.zadn.vn/upload/media/2019/6/5/ecard03_weather.jpg");
    let wdec = decode_zinstant_bytes(&wfb).expect("weather flatbuffers");
    assert!(!wdec.contains("PROVINCE_ID"), "không được rò JS vào thẻ thời tiết: {wdec}");
    assert!(!wdec.contains("hours"), "không được rò JSON vào thẻ thời tiết: {wdec}");
    assert!(wdec.contains("ecard03_weather.jpg"));
    assert!(wdec.contains("Mây rải rác"));
}

// ---------------------------------------------------------------------------
// Payload thật (rich-cache live 2026-12-05): template nhắc hẹn & kết bạn
// ---------------------------------------------------------------------------

#[test]
fn reminder_remind_template_nen_khong_dump_en() {
    // Body thật cache `b6c7d630…` (templateId=10709, reminder|remind).
    let body = r#"<div><h3>reminder|remind</h3><p>Nhắc hẹn: Nhớ làm</p><p>Reminder: Nhớ làm</p><p>Chủ Nhật, 01 tháng 11 lúc 01:35</p><p>Sunday, November 1st at 01:35</p><p>MỞ LỊCH</p><p>OPEN CALENDAR</p><p><a class="btn">Xem</a></p></div>"#;
    let z = parse_zinstant_payload(body);
    assert_eq!(z.title, "Nhắc hẹn: Nhớ làm");
    assert!(z.description.contains("lúc 01:35"), "desc phải là dòng VI: {}", z.description);
    let texts: Vec<String> = z
        .blocks
        .iter()
        .filter_map(|b| match b {
            RichBlock::Paragraph(i) => Some(i.plain()),
            _ => None,
        })
        .collect();
    assert!(
        !texts.iter().any(|t| t.contains("Reminder:") || t.contains("November") || t.contains("OPEN CALENDAR")),
        "không còn dump EN: {texts:?}"
    );
    assert!(
        !z.blocks.iter().any(|b| matches!(b, RichBlock::Heading(h) if h.plain().contains("reminder|"))),
        "heading marker reminder| không được render"
    );
}

#[test]
fn reminder_new_template_ghep_cum_dong_tu() {
    // Body mẫu nhắc hẹn mới (reminder|new).
    let body = r#"<div><h3>reminder|new</h3><p>Bạn</p><p>Minh Anh</p><p>đã tạo một nhắc hẹn</p><p>created a reminder</p><p>THG 12</p><p>Nhớ làm</p><p>Thứ Bảy, 05 tháng 12 lúc 11:55</p><p>Saturday, December 5th at 11:55</p><p>Lặp lại hằng ngày</p><p>Repeats daily</p></div>"#;
    let z = parse_zinstant_payload(body);
    assert_eq!(z.title, "Minh Anh đã tạo một nhắc hẹn");
    assert!(z.description.contains("lúc 11:55"));
    let texts: Vec<String> = z
        .blocks
        .iter()
        .filter_map(|b| match b {
            RichBlock::Paragraph(i) => Some(i.plain()),
            _ => None,
        })
        .collect();
    assert!(
        !texts.iter().any(|t| t.contains("created a") || t.contains("Repeats") || t.contains("December") || t == "Bạn"),
        "không còn rác EN/junk: {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "Nhớ làm"), "tên nhắc hẹn còn lại: {texts:?}");
}

#[test]
fn new_friend_template_dung_greeting_sticker_row() {
    // Template 16321 (kết bạn): slider sticker id → RichGreeting, blocks rỗng.
    let body = r#"<html lang="en"><head><meta name="viewport" content="target=new_friend"></head><body><div class="card_container" id="new_friend"><p class="title">Bạn và <span>.</span><i18n>You and <span>.</span></i18n></p><p class="title">&nbsp;đã trở thành bạn bè<i18n>has become friends</i18n></p><div id="19773" class="slider_item"><img class="sticker_img"></div><div id="18009" class="slider_item"><img class="sticker_img"></div><div id="23037" class="slider_item"><img class="sticker_img"></div></div></body></html>"#;
    let z = parse_zinstant_payload(body);
    let g = z.greeting.expect("template new_friend phải dựng greeting");
    assert_eq!(g.stickers.len(), 3);
    assert!(g.stickers.contains(&(19773, 0, 7)));
    assert!(g.sticker_id > 0);
    assert!(z.blocks.is_empty(), "blocks phải rỗng khi greeting dựng xong: {:?}", z.blocks);
}

#[test]
fn new_friend_prehydrate_va_theme_click_data_khong_404_va_bo_placeholder() {
    // 1. Pre-hydrate: templateId=16321 + bundle_data.friend_uid phải dựng sẵn RichGreeting ngay
    // để chat.rs render thẳng `.ecard-row`, không bao giờ bọc khung "Thông báo OA".
    let content = json!({
        "params": json!({
            "item": {
                "zinstantdata_id": "templateId=16321",
                "bundle_data": "{\"friend_uid\": \"123456789\"}",
                "data_url": "https://zinst-stc.zadn.vn/static/4e/16321/sample"
            },
            "customMsg": {
                "msg": { "vi": "Bạn vừa kết bạn với Nguyễn Tiến Huy" }
            }
        }).to_string()
    })
    .to_string();
    let local = rich_from_content("chat.webcontent", &content).expect("local new_friend");
    assert_eq!(local.title, "Bạn vừa kết bạn với Nguyễn Tiến Huy");
    assert!(!local.data_url.is_empty());
    let lg = local.greeting.as_ref().expect("phải nhận diện greeting trước hydrate");
    assert_eq!(lg.friend_uid, "123456789");

    // 2. Hydrate HTML: ưu tiên `data-click-data` từ `<zinstant-attr-theme>` (`29557`, catId `10882`)
    // thay vì `<div id="28838">` bị 404, và loại sạch dòng placeholder "Bạn và .".
    let html = r#"<html lang="en"><head><meta name="viewport" content="target=new_friend"><style>._s1--theme-dark{background-image:url(https://res-zalo.zadn.vn/upload/media/dark.png);}<zinstant-attr-theme>[{"id":"_s13","_s13":{"data-click-data":"{&quot;id&quot;:&quot;29557&quot;,&quot;catId&quot;:&quot;10882&quot;,&quot;type&quot;:&quot;3&quot;}","data-click-action":"action.open.sendsticker"}}]</zinstant-attr-theme></style></head><body><div class="card_container _s1" id="new_friend"><p class="title">Bạn và <span id="friend_name">.</span></p><div id="28838" class="slider_item _s13"><img class="sticker_img"></div></div></body></html>"#;
    let parsed = parse_zinstant_payload(html);
    let merged = merge_zinstant(&local, &parsed);
    let mg = merged.greeting.expect("merged greeting");
    assert_eq!(mg.friend_uid, "123456789");
    assert!(mg.stickers.contains(&(29557, 10882, 3)), "phải lấy đúng id/catId/type từ theme: {:?}", mg.stickers);
    assert!(!mg.stickers.iter().any(|(id, _, _)| *id == 28838), "không được dùng id 404 28838");
    assert!(!merged.subtitle.contains("Bạn và ."), "không giữ placeholder Bạn và .: {:?}", merged.subtitle);
    assert!(mg.is_new_friend && !mg.is_birthday);
}

#[test]
fn birthday_ecard_and_zinstant_never_flag_as_new_friend() {
    let bday_ecard = json!({
        "title": "Hôm nay là sinh nhật của Võ Như Vinh",
        "description": "Hãy gửi lời chúc mừng sinh nhật đến bạn ấy",
        "href": "https://res-zalo.zadn.vn/upload/media/2021/ecard_bd_01.png",
        "params": json!({
            "actions": [{
                "actionId": "action.open.sendsticker",
                "data": { "catId": 10651, "id": 26236, "type": 7 }
            }]
        }).to_string()
    })
    .to_string();
    let rich_ec = rich_from_content("chat.ecard", &bday_ecard).expect("birthday ecard");
    let g_ec = rich_ec.greeting.expect("birthday greeting");
    assert!(g_ec.is_birthday, "phải đánh dấu is_birthday = true");
    assert!(!g_ec.is_new_friend, "thiệp sinh nhật tuyệt đối không được bật is_new_friend");

    let bday_zin = json!({
        "params": json!({
            "item": {
                "zinstantdata_id": "templateId=99887",
                "bundle_data": "{\"friend_uid\": \"987654321\"}",
                "data_url": "https://zinst-stc.zadn.vn/static/bd/sample"
            },
            "customMsg": {
                "msg": { "vi": "Chúc mừng sinh nhật Nguyễn Duy Hùng" }
            }
        }).to_string()
    })
    .to_string();
    let rich_zin = rich_from_content("chat.webcontent", &bday_zin).expect("birthday zinstant");
    let g_zin = rich_zin.greeting.expect("birthday zinstant greeting");
    assert!(g_zin.is_birthday && !g_zin.is_new_friend);
}

#[test]
fn rich_from_content_extracts_sync_multi_attaches_sub_cards() {
    let content = json!({
        "title": "SỐT NHẸ, TƯỞNG CẢM CÚM",
        "description": "Cứu sống bệnh nhân nguy kịch do sốt xuất huyết",
        "href": "https://oa.zalo.me/longchau/main",
        "thumb": "https://cdn.zadn.vn/hero.jpg",
        "attaches": [
            {
                "title": "SỐT NHẸ, TƯỞNG CẢM CÚM",
                "href": "https://oa.zalo.me/longchau/main",
                "thumb": "https://cdn.zadn.vn/hero.jpg"
            },
            {
                "title": "LONG CHÂU CÓ ĐẦY ĐỦ VẮC XIN PHÒNG SỐT XUẤT HUYẾT",
                "href": "https://oa.zalo.me/longchau/sub1",
                "thumb": "https://cdn.zadn.vn/sub1.jpg"
            },
            {
                "title": "GIẢM ĐẾN 80.2% NGUY CƠ MẮC BỆNH",
                "href": "https://oa.zalo.me/longchau/sub2",
                "thumb": "https://cdn.zadn.vn/sub2.jpg"
            },
            {
                "title": "ƯU ĐÃI ĐẶC BIỆT: GIẢM NGAY 100K",
                "href": "https://oa.zalo.me/longchau/sub3",
                "thumb": "https://cdn.zadn.vn/sub3.jpg"
            }
        ]
    })
    .to_string();

    let rich = rich_from_content("chat.list.action", &content).expect("decodable OA multi-item");
    assert!(rich.cards.len() >= 4, "phải giữ cả header lẫn 3 mục con: {:?}", rich.cards);
    assert!(rich.cards.iter().any(|c| c.title.contains("ĐẦY ĐỦ VẮC XIN") && c.url == "https://oa.zalo.me/longchau/sub1"));
    assert!(rich.cards.iter().any(|c| c.title.contains("80.2%") && c.url == "https://oa.zalo.me/longchau/sub2"));
    assert!(rich.cards.iter().any(|c| c.title.contains("GIẢM NGAY 100K") && c.url == "https://oa.zalo.me/longchau/sub3"));
}

#[test]
fn rich_from_content_extracts_zns_table_footer_and_phone_button() {
    let params = json!({
        "elements": [
            { "type": "banner", "image_url": "https://cdn.zadn.vn/lc-logo.png" },
            { "type": "header", "content": "QUÝ KHÁCH ĐÃ ĐẶT LỊCH HẸN THÀNH CÔNG!" },
            { "type": "text", "content": "Long Châu xác nhận lịch hẹn tiêm chủng của Quý khách như sau:" },
            {
                "type": "table",
                "content": [
                    { "key": "Mã tiêm chủng:", "value": "LP5370992" },
                    { "key": "Ngày tiêm chủng:", "value": "14/12/2026" }
                ]
            },
            { "type": "text", "content": "Quý khách lưu ý: Mang theo sổ tiêm chủng." }
        ],
        "buttons": [
            {
                "title": "Liên hệ Tổng đài",
                "type": "oa.open.phone",
                "payload": { "phone_code": "18006928" }
            }
        ]
    })
    .to_string();
    let content = json!({ "params": params }).to_string();

    let rich = rich_from_content("chat.webcontent", &content).expect("decodable ZNS card");
    assert_eq!(rich.title, "QUÝ KHÁCH ĐÃ ĐẶT LỊCH HẸN THÀNH CÔNG!");
    assert_eq!(rich.banner, "https://cdn.zadn.vn/lc-logo.png");
    assert!(rich.blocks.iter().any(|b| matches!(
        b,
        RichBlock::Table(rows) if rows.len() == 2 && rows[0].1 == "LP5370992" && rows[1].1 == "14/12/2026"
    )));
    assert!(rich.blocks.iter().any(|b| matches!(
        b,
        RichBlock::Button { label, url, .. } if label == "Liên hệ Tổng đài" && url == "tel:18006928"
    )));
}

#[test]
fn parse_zinstant_html_extracts_table_rows() {
    let html = "<div><h3>Xác nhận</h3><table><tr><td>Mã</td><td>MB-01</td></tr><tr><td>Ngày</td><td>09/12/2026</td></tr></table></div>";
    let parsed = parse_zinstant_html(html);
    assert!(parsed.blocks.iter().any(|b| matches!(
        b,
        RichBlock::Table(rows) if rows.len() == 2 && rows[0] == ("Mã".to_string(), "MB-01".to_string())
    )));
}

#[test]
fn rich_from_content_decodes_gzip_base64_zinstant_v2_bundle_data() {
    use base64::Engine as _;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    let bundle_json = json!({
        "logo": {
            "light": "https://cdn.zadn.vn/lc-light.png",
            "dark": "https://cdn.zadn.vn/lc-dark.png"
        },
        "elements": [
            { "type": "header", "content": "ĐẶT LỊCH THÀNH CÔNG" },
            {
                "type": "table",
                "content": [
                    { "key": "Mã lịch hẹn:", "value": "LP5370992" },
                    { "key": "Ngày:", "value": "14/12/2026" }
                ]
            },
            { "type": "text", "content": "Quý khách vui lòng đến đúng giờ." }
        ],
        "buttons": [
            { "title": "Liên hệ Tổng đài", "type": "oa.open.phone", "phone_number": "18006928" }
        ]
    })
    .to_string();
    let payload = json!({
        "item": { "zinstantdata_id": "templateId=17175", "data_type": 2, "data_url": "https://zinst-stc.zadn.vn/static/4e/17175/a" },
        "pcItem": { "zinstantdata_id": "templateId=17175", "data_type": 4, "data_url": "https://zinst-stc.zadn.vn/static/4e/17175/b" },
        "bundle_data": bundle_json
    })
    .to_string();
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(payload.as_bytes()).unwrap();
    let gz = enc.finish().unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&gz);

    let content = json!({
        "zinstantData": { "type": 0, "data": b64 },
        "zinstantMsg": {
            "type": 27,
            "customMsg": { "msg": { "vi": "ĐẶT LỊCH THÀNH CÔNG\nXác nhận như sau:" }, "highLightsV2": [] }
        }
    })
    .to_string();

    let rich = rich_from_content("chat.webcontent.v2", &content).expect("decodable v2 gzip bundle");
    assert!(rich.renderable());
    assert_eq!(rich.banner, "https://cdn.zadn.vn/lc-light.png");
    assert_eq!(rich.banner_dark.as_deref(), Some("https://cdn.zadn.vn/lc-dark.png"));
    assert!(rich.data_url.is_empty(), "generic template data_url phải được tắt khi bundle_data đã đủ dữ liệu");
    assert!(rich.blocks.iter().any(|b| matches!(b, RichBlock::Table(r) if r.len() == 2)));
    assert!(rich.blocks.iter().any(|b| matches!(b, RichBlock::Button { url, .. } if url == "tel:18006928")));
}

#[test]
fn rich_from_content_decodes_top_level_array_chat_list_action() {
    let content = json!([
        {
            "title": "Bản tin chính",
            "description": "Tóm tắt",
            "href": "https://oa.example.vn/main",
            "thumb": "https://cdn.zadn.vn/main.jpg"
        },
        {
            "title": "Mục con 1",
            "href": "https://oa.example.vn/sub1",
            "thumb": "https://cdn.zadn.vn/s1.jpg"
        },
        {
            "title": "Mục con 2",
            "href": "https://oa.example.vn/sub2",
            "thumb": "https://cdn.zadn.vn/s2.jpg"
        }
    ])
    .to_string();

    let rich = rich_from_content("chat.list.action", &content).expect("array chat.list.action");
    assert_eq!(rich.title, "Bản tin chính");
    assert_eq!(rich.cards.len(), 3);
    assert_eq!(rich.cards[1].title, "Mục con 1");
    assert_eq!(rich.cards[2].title, "Mục con 2");
}

#[test]
fn rich_from_content_decodes_zns_sections_long_chau_and_mbbank() {
    use base64::Engine as _;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    let encode_v2 = |bundle_val: Value, fallback_vi: &str| -> String {
        let payload = json!({
            "item": { "zinstantdata_id": "templateId=17175", "data_type": 2, "data_url": "https://zinst-stc.zadn.vn/static/4e/17175/a" },
            "pcItem": { "zinstantdata_id": "templateId=17175", "data_type": 4, "data_url": "https://zinst-stc.zadn.vn/static/4e/17175/b" },
            "bundle_data": bundle_val.to_string(),
        })
        .to_string();
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload.as_bytes()).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(enc.finish().unwrap());
        json!({
            "zinstantData": { "type": 0, "data": b64 },
            "zinstantMsg": { "type": 27, "customMsg": { "msg": { "vi": fallback_vi }, "highLightsV2": [] } }
        })
        .to_string()
    };

    // 1. Long Châu: logo {l, d} + title + p + table [{k, v}] + p + cta (phone)
    let lc = encode_v2(
        json!({
            "oa_id": "307728113",
            "sections": [
                { "logo": { "l": "https://stc-oa.zdn.vn/uploads/lc-light.png", "d": "https://stc-oa.zdn.vn/uploads/lc-dark.png" } },
                { "title": "QUÝ KHÁCH ĐÃ ĐẶT LỊCH HẸN THÀNH CÔNG!" },
                { "p": "Long Châu xác nhận lịch hẹn tiêm chủng của Quý khách như sau:" },
                { "table": [
                    { "k": "Người tiêm chủng:", "v": "Nguyễn Văn A" },
                    { "k": "Mã tiêm chủng:", "v": "LP5370992" }
                ] },
                { "p": "Quý khách lưu ý:<br/>Mang theo sổ tiêm chủng." },
                { "cta": [
                    { "type": "button-primary", "text": "Liên hệ Tổng đài", "action": "oa.open.phone", "data": "18006928" }
                ] }
            ]
        }),
        "QUÝ KHÁCH ĐÃ ĐẶT LỊCH HẸN THÀNH CÔNG!\nLong Châu xác nhận...",
    );
    let r_lc = rich_from_content("chat.webcontent.v2", &lc).expect("Long Chau ZNS");
    assert_eq!(r_lc.logo, "https://stc-oa.zdn.vn/uploads/lc-light.png");
    assert_eq!(r_lc.logo_dark.as_deref(), Some("https://stc-oa.zdn.vn/uploads/lc-dark.png"));
    assert_eq!(r_lc.title, "QUÝ KHÁCH ĐÃ ĐẶT LỊCH HẸN THÀNH CÔNG!");
    assert!(r_lc.data_url.is_empty());
    assert!(r_lc.blocks.iter().any(|b| matches!(b, RichBlock::Table(rows) if rows.len() == 2 && rows[1].1 == "LP5370992")));
    assert!(r_lc.blocks.iter().any(|b| matches!(
        b,
        RichBlock::Button { label, url, action }
            if label == "Liên hệ Tổng đài" && url == "tel:18006928" && action.starts_with("zns.primary")
    )));
    // Không giữ đoạn fallback thô trùng lặp từ customMsg
    assert!(!r_lc.blocks.iter().any(|b| matches!(b, RichBlock::Paragraph(p) if p.plain().contains("QUÝ KHÁCH ĐÃ ĐẶT LỊCH HẸN"))));

    // 2. MBBank: slider + title + p có <span class="param">/<b> + table + p + 2 cta (primary + secondary)
    let mb = encode_v2(
        json!({
            "oa_id": "401122334",
            "sections": [
                { "slider": { "duration": 3000, "items": [{ "image": "https://stc-oa.zdn.vn/uploads/mb-banner.jpg" }] } },
                { "title": "+1 cặp vé Golden Disc Awards 2027" },
                { "p": "Quý khách <span class=\"param\">NGUYEN VAN A</span> (mã: <b>12345</b>) ơi!" },
                { "table": [
                    { "k": "Tổng số lượt quay", "v": "Không giới hạn" }
                ] },
                { "cta": [
                    { "type": "button-primary", "text": "Chương trình tặng vé", "action": "action.open.outapp", "data": "https://mbbank.com.vn/promo" },
                    { "type": "button-secondary", "text": "Độc quyền mua vé sớm", "action": "action.open.inapp", "data_detail": "{\"url\":\"https://mbbank.com.vn/presale\"}" }
                ] }
            ]
        }),
        "+1 cặp vé Golden Disc Awards 2027",
    );
    let r_mb = rich_from_content("chat.webcontent.v2", &mb).expect("MBBank ZNS");
    assert_eq!(r_mb.banner, "https://stc-oa.zdn.vn/uploads/mb-banner.jpg");
    assert!(r_mb.blocks.iter().any(|b| match b {
        RichBlock::Paragraph(inl) => inl.0.iter().any(|sp| sp.bold && sp.text.contains("NGUYEN VAN A"))
            && inl.0.iter().any(|sp| sp.bold && sp.text.contains("12345")),
        _ => false,
    }));
    let cta_btns: Vec<(&str, &str, &str)> = r_mb
        .blocks
        .iter()
        .filter_map(|b| match b {
            RichBlock::Button { label, url, action } => Some((label.as_str(), url.as_str(), action.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(cta_btns.len(), 2);
    assert_eq!(cta_btns[0].0, "Chương trình tặng vé");
    assert!(cta_btns[0].2.starts_with("zns.primary"));
    assert_eq!(cta_btns[1].0, "Độc quyền mua vé sớm");
    assert_eq!(cta_btns[1].1, "https://mbbank.com.vn/presale");
    assert!(cta_btns[1].2.starts_with("zns.secondary"));
}

#[test]
fn rich_from_content_strips_literal_null_and_rescues_wrapped_oa_array() {
    let arr = json!([
        {
            "title": "+20% Viettel - Thứ Năm may mắn, nạp thẻ liền tay!",
            "description": "Tặng 20% giá trị thẻ nạp trong ngày khuyến mại.",
            "href": "https://oa.zalo.me/viettel/promo",
            "thumb": "https://cdn.zadn.vn/viettel-banner.jpg"
        },
        {
            "title": "Nạp ngay trên Zalo",
            "description": "null",
            "href": "https://oa.zalo.me/viettel/topup",
            "thumb": "https://cdn.zadn.vn/topup-icon.png"
        }
    ]);
    // 1. Dạng mảng OA chuẩn có `"description": "null"` ở thẻ con.
    let r1 = rich_from_content("chat.list.action", &arr.to_string()).expect("OA array");
    assert_eq!(r1.title, "+20% Viettel - Thứ Năm may mắn, nạp thẻ liền tay!");
    assert_eq!(r1.banner, "https://cdn.zadn.vn/viettel-banner.jpg");
    let sub = r1
        .cards
        .iter()
        .find(|c| c.title == "Nạp ngay trên Zalo")
        .expect("sub-card Nạp ngay trên Zalo");
    assert!(
        sub.description.is_empty(),
        "chuỗi 'null' phải bị lọc sạch: {:?}",
        sub.description
    );

    // 2. Dạng dòng cũ lỡ bị `embed_meta_in_content` bọc dưới `{"text": "[...]"}`.
    let wrapped = json!({ "text": arr.to_string() }).to_string();
    let r2 = rich_from_content("chat.list.action", &wrapped).expect("rescued wrapped OA array");
    assert_eq!(r2.title, "+20% Viettel - Thứ Năm may mắn, nạp thẻ liền tay!");
    assert_eq!(r2.banner, "https://cdn.zadn.vn/viettel-banner.jpg");
    assert!(r2.cards.iter().any(|c| c.title == "Nạp ngay trên Zalo" && c.description.is_empty()));
}

#[test]
fn parse_html_comment_bi_bo_qua_ke_ca_khi_chua_dau_lon_hon() {
    let nodes = parse_html("<p>a<!-- x > y -->b</p>");
    let HN::El(p) = &nodes[0] else {
        panic!("phải là element <p>");
    };
    let text: String = p
        .kids
        .iter()
        .filter_map(|k| match k {
            HN::Text(t) => Some(t.as_str()),
            HN::El(_) => None,
        })
        .collect();
    assert_eq!(text, "ab");
}

#[test]
fn parse_html_khong_panic_voi_bang_dau_cham_than_ky_tu_nhieu_byte() {
    // `<!` theo sau ký tự UTF-8 2 byte: bản cũ cắt chuỗi giữa ký tự và panic.
    let _ = parse_html("<!é>");
    let _ = parse_html("x<!ệ");
}

#[test]
fn parse_html_gioi_han_do_sau_long_the() {
    let n = 20_000;
    let src = format!("{}x{}", "<div>".repeat(n), "</div>".repeat(n));
    let nodes = parse_html(&src);
    fn depth(nodes: &[HN]) -> usize {
        nodes
            .iter()
            .map(|n| match n {
                HN::El(e) => 1 + depth(&e.kids),
                HN::Text(_) => 0,
            })
            .max()
            .unwrap_or(0)
    }
    assert!(depth(&nodes) <= MAX_HTML_DEPTH + 1);
}

#[test]
fn giai_nen_vuot_gioi_han_bi_tu_choi() {
    use std::io::Write as _;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(&vec![b'a'; (MAX_DECOMPRESSED_BYTES + 1) as usize]).unwrap();
    let bomb = enc.finish().unwrap();
    assert!(bomb.len() < 64 * 1024, "payload nén phải nhỏ");
    assert!(decode_zinstant_bytes(&bomb).is_err());

    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(b"<div>ok</div>").unwrap();
    assert_eq!(decode_zinstant_bytes(&enc.finish().unwrap()).unwrap(), "<div>ok</div>");
}
