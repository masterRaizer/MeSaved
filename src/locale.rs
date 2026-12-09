//! Country → primary locale mapping and Accept-Language construction.

/// ISO-3166 alpha-2 country code → primary BCP-47 locale used by most
/// desktop browsers sold/configured in that market.
static COUNTRY_LOCALES: &[(&str, &str)] = &[
    ("AD", "ca-AD"), ("AE", "ar-AE"), ("AF", "fa-AF"), ("AG", "en-AG"), ("AI", "en-AI"), ("AL", "sq-AL"),
    ("AM", "hy-AM"), ("AO", "pt-AO"), ("AR", "es-AR"), ("AS", "en-AS"), ("AT", "de-AT"), ("AU", "en-AU"),
    ("AW", "nl-AW"), ("AX", "sv-AX"), ("AZ", "az-AZ"), ("BA", "bs-BA"), ("BB", "en-BB"), ("BD", "bn-BD"),
    ("BE", "nl-BE"), ("BF", "fr-BF"), ("BG", "bg-BG"), ("BH", "ar-BH"), ("BI", "fr-BI"), ("BJ", "fr-BJ"),
    ("BM", "en-BM"), ("BN", "ms-BN"), ("BO", "es-BO"), ("BR", "pt-BR"), ("BS", "en-BS"), ("BT", "dz-BT"),
    ("BW", "en-BW"), ("BY", "be-BY"), ("BZ", "en-BZ"), ("CA", "en-CA"), ("CD", "fr-CD"), ("CF", "fr-CF"),
    ("CG", "fr-CG"), ("CH", "de-CH"), ("CI", "fr-CI"), ("CL", "es-CL"), ("CM", "fr-CM"), ("CN", "zh-CN"),
    ("CO", "es-CO"), ("CR", "es-CR"), ("CU", "es-CU"), ("CV", "pt-CV"), ("CW", "nl-CW"), ("CY", "el-CY"),
    ("CZ", "cs-CZ"), ("DE", "de-DE"), ("DJ", "fr-DJ"), ("DK", "da-DK"), ("DM", "en-DM"), ("DO", "es-DO"),
    ("DZ", "ar-DZ"), ("EC", "es-EC"), ("EE", "et-EE"), ("EG", "ar-EG"), ("ER", "ti-ER"), ("ES", "es-ES"),
    ("ET", "am-ET"), ("FI", "fi-FI"), ("FJ", "en-FJ"), ("FM", "en-FM"), ("FO", "fo-FO"), ("FR", "fr-FR"),
    ("GA", "fr-GA"), ("GB", "en-GB"), ("GD", "en-GD"), ("GE", "ka-GE"), ("GF", "fr-GF"), ("GG", "en-GG"),
    ("GH", "en-GH"), ("GI", "en-GI"), ("GL", "kl-GL"), ("GM", "en-GM"), ("GN", "fr-GN"), ("GP", "fr-GP"),
    ("GQ", "es-GQ"), ("GR", "el-GR"), ("GT", "es-GT"), ("GU", "en-GU"), ("GW", "pt-GW"), ("GY", "en-GY"),
    ("HK", "zh-HK"), ("HN", "es-HN"), ("HR", "hr-HR"), ("HT", "fr-HT"), ("HU", "hu-HU"), ("ID", "id-ID"),
    ("IE", "en-IE"), ("IL", "he-IL"), ("IM", "en-IM"), ("IN", "en-IN"), ("IQ", "ar-IQ"), ("IR", "fa-IR"),
    ("IS", "is-IS"), ("IT", "it-IT"), ("JE", "en-JE"), ("JM", "en-JM"), ("JO", "ar-JO"), ("JP", "ja-JP"),
    ("KE", "en-KE"), ("KG", "ky-KG"), ("KH", "km-KH"), ("KI", "en-KI"), ("KM", "ar-KM"), ("KN", "en-KN"),
    ("KP", "ko-KP"), ("KR", "ko-KR"), ("KW", "ar-KW"), ("KY", "en-KY"), ("KZ", "kk-KZ"), ("LA", "lo-LA"),
    ("LB", "ar-LB"), ("LC", "en-LC"), ("LI", "de-LI"), ("LK", "si-LK"), ("LR", "en-LR"), ("LS", "en-LS"),
    ("LT", "lt-LT"), ("LU", "fr-LU"), ("LV", "lv-LV"), ("LY", "ar-LY"), ("MA", "ar-MA"), ("MC", "fr-MC"),
    ("MD", "ro-MD"), ("ME", "sr-ME"), ("MF", "fr-MF"), ("MG", "mg-MG"), ("MH", "en-MH"), ("MK", "mk-MK"),
    ("ML", "fr-ML"), ("MM", "my-MM"), ("MN", "mn-MN"), ("MO", "zh-MO"), ("MQ", "fr-MQ"), ("MR", "ar-MR"),
    ("MT", "mt-MT"), ("MU", "en-MU"), ("MV", "dv-MV"), ("MW", "en-MW"), ("MX", "es-MX"), ("MY", "ms-MY"),
    ("MZ", "pt-MZ"), ("NA", "en-NA"), ("NC", "fr-NC"), ("NE", "fr-NE"), ("NG", "en-NG"), ("NI", "es-NI"),
    ("NL", "nl-NL"), ("NO", "nb-NO"), ("NP", "ne-NP"), ("NR", "en-NR"), ("NZ", "en-NZ"), ("OM", "ar-OM"),
    ("PA", "es-PA"), ("PE", "es-PE"), ("PF", "fr-PF"), ("PG", "en-PG"), ("PH", "en-PH"), ("PK", "ur-PK"),
    ("PL", "pl-PL"), ("PR", "es-PR"), ("PS", "ar-PS"), ("PT", "pt-PT"), ("PW", "en-PW"), ("PY", "es-PY"),
    ("QA", "ar-QA"), ("RE", "fr-RE"), ("RO", "ro-RO"), ("RS", "sr-RS"), ("RU", "ru-RU"), ("RW", "rw-RW"),
    ("SA", "ar-SA"), ("SB", "en-SB"), ("SC", "en-SC"), ("SD", "ar-SD"), ("SE", "sv-SE"), ("SG", "en-SG"),
    ("SI", "sl-SI"), ("SK", "sk-SK"), ("SL", "en-SL"), ("SM", "it-SM"), ("SN", "fr-SN"), ("SO", "so-SO"),
    ("SR", "nl-SR"), ("SS", "en-SS"), ("ST", "pt-ST"), ("SV", "es-SV"), ("SX", "nl-SX"), ("SY", "ar-SY"),
    ("SZ", "en-SZ"), ("TC", "en-TC"), ("TD", "fr-TD"), ("TG", "fr-TG"), ("TH", "th-TH"), ("TJ", "tg-TJ"),
    ("TL", "pt-TL"), ("TM", "tk-TM"), ("TN", "ar-TN"), ("TO", "to-TO"), ("TR", "tr-TR"), ("TT", "en-TT"),
    ("TV", "en-TV"), ("TW", "zh-TW"), ("TZ", "sw-TZ"), ("UA", "uk-UA"), ("UG", "en-UG"), ("US", "en-US"),
    ("UY", "es-UY"), ("UZ", "uz-UZ"), ("VA", "it-VA"), ("VC", "en-VC"), ("VE", "es-VE"), ("VG", "en-VG"),
    ("VI", "en-VI"), ("VN", "vi-VN"), ("VU", "bi-VU"), ("WS", "sm-WS"), ("XK", "sq-XK"), ("YE", "ar-YE"),
    ("YT", "fr-YT"), ("ZA", "en-ZA"), ("ZM", "en-ZM"), ("ZW", "en-ZW"),
];

/// Primary locale for a country code (`"TR"` → `"tr-TR"`), `en-US` if unknown.
pub fn locale_for_country(code: &str) -> String {
    let code = code.trim().to_ascii_uppercase();
    COUNTRY_LOCALES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, l)| (*l).to_string())
        .unwrap_or_else(|| "en-US".to_string())
}

/// Normalise user input like `tr_tr` / `TR-tr` to `tr-TR`.
pub fn normalize_locale(input: &str) -> Option<String> {
    let s = input.trim().replace('_', "-");
    let mut parts = s.split('-');
    let lang = parts.next()?.to_ascii_lowercase();
    if !(2..=3).contains(&lang.len()) || !lang.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    match parts.next() {
        None => Some(lang),
        Some(region) => {
            let ok = (region.len() == 2 && region.chars().all(|c| c.is_ascii_alphabetic()))
                || (region.len() == 3 && region.chars().all(|c| c.is_ascii_digit()));
            if !ok || parts.next().is_some() {
                return None;
            }
            Some(format!("{lang}-{}", region.to_ascii_uppercase()))
        }
    }
}

/// Language list for Chromium's `intl.accept_languages` preference, e.g.
/// `tr-TR` → `tr-TR,tr,en-US,en` (Chromium adds q-values itself).
pub fn accept_languages(locale: &str) -> String {
    let locale = normalize_locale(locale).unwrap_or_else(|| "en-US".into());
    let lang = locale.split('-').next().unwrap_or("en").to_string();
    let mut list: Vec<String> = vec![locale.clone()];
    if lang != locale {
        list.push(lang.clone());
    }
    if lang != "en" {
        list.push("en-US".into());
        list.push("en".into());
    } else if locale != "en-US" {
        list.push("en-US".into());
    }
    list.dedup();
    list.join(",")
}

/// Accept-Language header value with explicit q-values, as Chromium sends it.
pub fn accept_language_header(locale: &str) -> String {
    accept_languages(locale)
        .split(',')
        .enumerate()
        .map(|(i, l)| if i == 0 { l.to_string() } else { format!("{l};q={:.1}", (10 - i.min(9)) as f32 / 10.0) })
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_countries() {
        assert_eq!(locale_for_country("TR"), "tr-TR");
        assert_eq!(locale_for_country("de"), "de-DE");
        assert_eq!(locale_for_country("BR"), "pt-BR");
        assert_eq!(locale_for_country("??"), "en-US");
    }

    #[test]
    fn table_is_well_formed() {
        for (c, l) in COUNTRY_LOCALES {
            assert_eq!(c.len(), 2);
            assert_eq!(normalize_locale(l).as_deref(), Some(*l), "{c}");
            assert!(l.ends_with(c), "{c} -> {l}");
        }
    }

    #[test]
    fn builds_accept_languages() {
        assert_eq!(accept_languages("tr-TR"), "tr-TR,tr,en-US,en");
        assert_eq!(accept_languages("en-US"), "en-US,en");
        assert_eq!(accept_languages("en-GB"), "en-GB,en,en-US");
        assert_eq!(accept_language_header("tr-TR"), "tr-TR,tr;q=0.9,en-US;q=0.8,en;q=0.7");
    }

    #[test]
    fn normalizes() {
        assert_eq!(normalize_locale("tr_tr").as_deref(), Some("tr-TR"));
        assert_eq!(normalize_locale("es-419").as_deref(), Some("es-419"));
        assert_eq!(normalize_locale("x").as_deref(), None);
    }
}
