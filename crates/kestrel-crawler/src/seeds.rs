//! Curated global seed list spanning encyclopedic, technical documentation,
//! open science, standards, and multilingual international portals.

/// A curated global crawl seed with language, region, category, and priority tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedEntry {
    pub url: &'static str,
    pub lang: &'static str,
    pub region: &'static str,
    pub category: &'static str,
    /// Frontier priority tier (`0` = highest authority seed).
    pub priority: u8,
}

/// Curated global web seed list for bootstrapping Kestrel's independent search index.
pub const GLOBAL_SEEDS: &[SeedEntry] = &[
    // --- Encyclopedic & Open Knowledge (Multilingual) ---
    SeedEntry {
        url: "https://en.wikipedia.org/wiki/Main_Page",
        lang: "en",
        region: "global",
        category: "encyclopedia",
        priority: 0,
    },
    SeedEntry {
        url: "https://tr.wikipedia.org/wiki/Anasayfa",
        lang: "tr",
        region: "TR",
        category: "encyclopedia",
        priority: 0,
    },
    SeedEntry {
        url: "https://de.wikipedia.org/wiki/Wikipedia:Hauptseite",
        lang: "de",
        region: "DE",
        category: "encyclopedia",
        priority: 0,
    },
    SeedEntry {
        url: "https://fr.wikipedia.org/wiki/Wikip%C3%A9dia:Accueil_principal",
        lang: "fr",
        region: "FR",
        category: "encyclopedia",
        priority: 0,
    },
    SeedEntry {
        url: "https://ja.wikipedia.org/wiki/%E3%83%A1%E3%82%A4%E3%83%B3%E3%83%9A%E3%83%BC%E3%82%B8",
        lang: "ja",
        region: "JP",
        category: "encyclopedia",
        priority: 0,
    },
    SeedEntry {
        url: "https://es.wikipedia.org/wiki/Wikipedia:Portada",
        lang: "es",
        region: "ES",
        category: "encyclopedia",
        priority: 0,
    },
    SeedEntry {
        url: "https://pt.wikipedia.org/wiki/Wikip%C3%A9dia:P%C3%A1gina_principal",
        lang: "pt",
        region: "BR",
        category: "encyclopedia",
        priority: 0,
    },
    SeedEntry {
        url: "https://ar.wikipedia.org/wiki/%D8%A7%D9%84%D8%B5%D9%81%D8%AD%D8%A9_%D8%A7%D9%84%D8%B1%D8%A6%D9%8A%D8%B3%D9%8A%D8%A9",
        lang: "ar",
        region: "MENA",
        category: "encyclopedia",
        priority: 0,
    },
    SeedEntry {
        url: "https://www.openstreetmap.org/",
        lang: "en",
        region: "global",
        category: "geodata",
        priority: 0,
    },
    SeedEntry {
        url: "https://www.gutenberg.org/",
        lang: "en",
        region: "global",
        category: "library",
        priority: 1,
    },
    // --- Developer Documentation & Open Standards ---
    SeedEntry {
        url: "https://developer.mozilla.org/en-US/",
        lang: "en",
        region: "global",
        category: "docs",
        priority: 0,
    },
    SeedEntry {
        url: "https://www.rust-lang.org/",
        lang: "en",
        region: "global",
        category: "docs",
        priority: 0,
    },
    SeedEntry {
        url: "https://doc.rust-lang.org/std/",
        lang: "en",
        region: "global",
        category: "docs",
        priority: 0,
    },
    SeedEntry {
        url: "https://www.kernel.org/",
        lang: "en",
        region: "global",
        category: "docs",
        priority: 0,
    },
    SeedEntry {
        url: "https://docs.kernel.org/",
        lang: "en",
        region: "global",
        category: "docs",
        priority: 0,
    },
    SeedEntry {
        url: "https://www.w3.org/",
        lang: "en",
        region: "global",
        category: "standards",
        priority: 0,
    },
    SeedEntry {
        url: "https://www.ietf.org/",
        lang: "en",
        region: "global",
        category: "standards",
        priority: 0,
    },
    SeedEntry {
        url: "https://docs.python.org/3/",
        lang: "en",
        region: "global",
        category: "docs",
        priority: 1,
    },
    SeedEntry {
        url: "https://developer.android.com/",
        lang: "en",
        region: "global",
        category: "docs",
        priority: 1,
    },
    SeedEntry {
        url: "https://www.gnu.org/",
        lang: "en",
        region: "global",
        category: "docs",
        priority: 1,
    },
    // --- Open Science & Research ---
    SeedEntry {
        url: "https://arxiv.org/",
        lang: "en",
        region: "global",
        category: "science",
        priority: 0,
    },
    SeedEntry {
        url: "https://www.nasa.gov/",
        lang: "en",
        region: "US",
        category: "science",
        priority: 1,
    },
    SeedEntry {
        url: "https://home.cern/",
        lang: "en",
        region: "EU",
        category: "science",
        priority: 1,
    },
    SeedEntry {
        url: "https://www.who.int/",
        lang: "en",
        region: "global",
        category: "science",
        priority: 1,
    },
    SeedEntry {
        url: "https://www.tubitak.gov.tr/",
        lang: "tr",
        region: "TR",
        category: "science",
        priority: 1,
    },
    // --- Global & Multilingual News / Public Portals ---
    SeedEntry {
        url: "https://www.bbc.com/news",
        lang: "en",
        region: "UK",
        category: "news",
        priority: 1,
    },
    SeedEntry {
        url: "https://www.npr.org/",
        lang: "en",
        region: "US",
        category: "news",
        priority: 1,
    },
    SeedEntry {
        url: "https://www.aa.com.tr/tr",
        lang: "tr",
        region: "TR",
        category: "news",
        priority: 1,
    },
    SeedEntry {
        url: "https://www.trthaber.com/",
        lang: "tr",
        region: "TR",
        category: "news",
        priority: 1,
    },
    SeedEntry {
        url: "https://www.dw.com/de/themen/s-9077",
        lang: "de",
        region: "DE",
        category: "news",
        priority: 1,
    },
    SeedEntry {
        url: "https://www.france24.com/fr/",
        lang: "fr",
        region: "FR",
        category: "news",
        priority: 1,
    },
    SeedEntry {
        url: "https://www3.nhk.or.jp/nhkworld/",
        lang: "ja",
        region: "JP",
        category: "news",
        priority: 1,
    },
    SeedEntry {
        url: "https://elpais.com/",
        lang: "es",
        region: "ES",
        category: "news",
        priority: 1,
    },
];

/// Return all curated global seed URLs as owned strings.
pub fn global_seed_urls() -> Vec<String> {
    GLOBAL_SEEDS.iter().map(|s| s.url.to_string()).collect()
}

/// Filter curated seeds by primary BCP-47 language code (e.g., `"en"`, `"tr"`, `"de"`, `"fr"`, `"ja"`).
pub fn seeds_by_lang(lang: &str) -> Vec<&'static SeedEntry> {
    let target = lang.to_ascii_lowercase();
    GLOBAL_SEEDS
        .iter()
        .filter(|s| s.lang == target)
        .collect()
}

/// Filter curated seeds by category (e.g., `"docs"`, `"encyclopedia"`, `"news"`, `"science"`).
pub fn seeds_by_category(category: &str) -> Vec<&'static SeedEntry> {
    let target = category.to_ascii_lowercase();
    GLOBAL_SEEDS
        .iter()
        .filter(|s| s.category == target)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::url_norm::UrlNormalizer;

    #[test]
    fn all_global_seeds_are_valid_normalizable_https_urls() {
        let norm = UrlNormalizer::default();
        assert!(GLOBAL_SEEDS.len() >= 25);
        for seed in GLOBAL_SEEDS {
            assert!(
                seed.url.starts_with("https://"),
                "seed must use HTTPS: {}",
                seed.url
            );
            assert!(
                norm.normalize(seed.url).is_ok(),
                "seed failed normalization: {}",
                seed.url
            );
        }
        assert!(!seeds_by_lang("en").is_empty());
        assert!(!seeds_by_lang("tr").is_empty());
        assert!(!seeds_by_lang("de").is_empty());
        assert!(!seeds_by_lang("fr").is_empty());
        assert!(!seeds_by_lang("ja").is_empty());
        assert!(!seeds_by_category("docs").is_empty());
    }
}
