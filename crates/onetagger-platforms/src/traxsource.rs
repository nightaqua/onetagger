use anyhow::Error;
use reqwest::blocking::Client;
use chrono::NaiveDate;
use scraper::{Html, Selector};
use onetagger_tagger::{Track, AudioFileInfo, TaggerConfig, AutotaggerSource, MatchingUtils, TrackNumber, AutotaggerSourceBuilder, PlatformInfo, supported_tags, TrackMatch, SupportedTag};

pub struct Traxsource {
    client: Client
}

impl Traxsource {
    // Create new instance
    pub fn new() -> Traxsource {
        let client = Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:85.0) Gecko/20100101 Firefox/85.0")
            .build()
            .unwrap();
        Traxsource {
            client
        }
    }

    pub fn search_tracks(&self, query: &str) -> Result<Vec<Track>, Error> {
        // Fetch
        debug!("Q: {}", query);
        let data = self.client.get("https://www.traxsource.com/search/tracks")
            .query(&[("term", query)])
            .send()?
            .text()?;

        // Minify and parse
        let data = String::from_utf8(minify_html::minify(&data.as_bytes(), &minify_html::Cfg::new()))?;
        let document = Html::parse_document(&data);

        // Track list
        let list_selector = Selector::parse("div#searchTrackList").unwrap();
        let track_list = document.select(&list_selector).next().ok_or(anyhow!("No results!"))?;
        // Select track
        let track_selector = Selector::parse("div.trk-row").unwrap();
        let mut tracks = vec![];
        for track_element in track_list.select(&track_selector) {
            // Get title
            let mut selector = Selector::parse("div.title").unwrap();
            let title_elem = track_element.select(&selector).next()
                .ok_or_else(|| anyhow!("Traxsource page structure changed (missing div.title) - the site may have updated its layout"))?;
            let title_vec = title_elem.text().collect::<Vec<_>>();
            let title = title_vec.get(0).ok_or_else(|| anyhow!("Traxsource track title was empty"))?.to_string();
            let (version, duration) = match title_vec.len() {
                3 => {
                    // Remove space at end because of duration
                    let mut v = title_vec[1].to_owned();
                    v.pop();
                    // Parse duration
                    let duration = MatchingUtils::parse_duration(title_vec[2])?;
                    (Some(v), duration)
                },
                _ => (None, MatchingUtils::parse_duration(
                    title_vec.get(1).ok_or_else(|| anyhow!("Traxsource title layout changed - missing duration text"))?
                )?)
            };

            // Get URL, ID
            selector = Selector::parse("a").unwrap();
            let title_link = title_elem.select(&selector).next()
                .ok_or_else(|| anyhow!("Traxsource page structure changed (missing track link)"))?;
            let title_href = title_link.value().attr("href")
                .ok_or_else(|| anyhow!("Traxsource track link is missing href"))?;
            let mut track_id = title_href.replace("/track/", "");
            track_id = track_id[..track_id.find("/").ok_or_else(|| anyhow!("Traxsource track URL format changed"))?].to_string();
            let url = format!("https://www.traxsource.com{}", title_href);

            // Artists
            selector = Selector::parse("div.artists a").unwrap();
            let artists: Vec<String> = track_element.select(&selector).filter_map(|e| {
                e.text().collect::<Vec<_>>().first().map(|s| s.to_string())
            }).collect();

            // Label
            selector = Selector::parse("div.label").unwrap();
            let label = track_element.select(&selector).next()
                .and_then(|e| e.text().collect::<Vec<_>>().first().map(|s| s.to_string()))
                .unwrap_or_default();

            // Key, BPM
            selector = Selector::parse("div.key-bpm").unwrap();
            let key_bpm_values = track_element.select(&selector).next()
                .map(|e| e.text().collect::<Vec<_>>()).unwrap_or_default();
            let mut key = None;
            let mut bpm: Option<i64> = None;
            if key_bpm_values.len() == 2 {
                key = Some(key_bpm_values[0].to_owned()
                    .replace("maj", "")
                    .replace("min", "m"));
                bpm = key_bpm_values[1].to_owned().parse().ok();
            }

            // Genre
            selector = Selector::parse("div.genre").unwrap();
            let genre = track_element.select(&selector).next().map(|e| e.text().collect::<Vec<_>>().first().map(|v| v.to_string())).flatten();

            // Release date - missing/unparseable date isn't fatal, just leaves release_date unset
            selector = Selector::parse("div.r-date").unwrap();
            let release_date = track_element.select(&selector).next()
                .and_then(|e| e.text().collect::<Vec<_>>().first().map(|s| s.to_string()))
                .map(|raw| raw.replace("Pre-order for ", "").trim().to_owned());

            // Art
            selector = Selector::parse("div.thumb img").unwrap();
            let art_url = track_element.select(&selector).next().and_then(|e| e.attr("src")).map(String::from);

            // Create track
            tracks.push(Track {
                platform: "traxsource".to_string(),
                version, artists, bpm, key, title, url,
                album_artists: vec![],
                label: Some(label),
                release_date: release_date.and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok()),
                genres: genre.map(|g| vec![g]).unwrap_or_default(),
                track_id: Some(track_id),
                release_id: None,
                duration: duration.into(),
                thumbnail: art_url,
                ..Default::default()
            })
        }

        Ok(tracks)
    }

    // Tracks in search don't have album name and art
    pub fn extend_track_traxsource(&self, track: &mut Track, album_meta: bool, album_art: bool) -> Result<(), Error> {
        // Fetch
        let data = self.client.get(&track.url)
            .send()?
            .text()?;
        
        // Minify and parse
        let data = String::from_utf8(minify_html::minify(data.as_bytes(), &minify_html::Cfg::new()))?;
        let document = Html::parse_document(&data);

        // Select album element - critical (needed for album + release_id), so a missing
        // element here is a real error rather than a silent skip.
        let mut selector = Selector::parse("div.ttl-info.ellip a").unwrap();
        let album_element = document.select(&selector).next()
            .ok_or_else(|| anyhow!("Traxsource page structure changed (missing album link) - the site may have updated its layout"))?;
        let album_url = album_element.value().attr("href")
            .ok_or_else(|| anyhow!("Traxsource album link is missing href"))?.to_string();
        let album_text = album_element.text().collect::<Vec<_>>();
        track.album = Some(album_text.first().ok_or_else(|| anyhow!("Traxsource album title was empty"))?.to_string());

        // Get release id
        let release_id = album_url.replace("/title/", "");
        track.release_id = Some(release_id[..release_id.find("/").ok_or_else(|| anyhow!("Traxsource album URL format changed"))?].to_string());

        // Album metadata
        if !album_meta {
            return Ok(());
        }
        let data = self.client.get(format!("https://www.traxsource.com{}", album_url))
            .send()?
            .text()?;
        // Minify and parse
        let data = String::from_utf8(minify_html::minify(data.as_bytes(), &minify_html::Cfg::new()))?;
        let document = Html::parse_document(&data);

        // Everything past this point is supplementary metadata - if Traxsource's page layout
        // changes and one of these elements goes missing, skip that one field rather than
        // failing the whole extend (which would otherwise discard the album/release_id we
        // already have).

        // Select catalog number
        selector = Selector::parse("div.cat-rdate").unwrap();
        track.catalog_number = document.select(&selector).next()
            .map(|e| e.text().collect::<Vec<_>>().join(" "))
            .and_then(|release_date| {
                let rd_split = release_date.split(" | ").collect::<Vec<_>>();
                (rd_split.len() >= 2).then(|| rd_split[0].trim().to_string())
            });

        // Album artists
        selector = Selector::parse("h1.artists").unwrap();
        if let Some(album_artists_element) = document.select(&selector).next() {
            let album_artists_text = album_artists_element.text().collect::<Vec<_>>().join(" ");
            track.album_artists = album_artists_text.split(",").map(|i| i.trim().to_string()).collect();
        }

        // Track number
        if let Some(track_id) = track.track_id.as_ref() {
            selector = Selector::parse(&format!("div.trk-row.ptk-{}", track_id)).unwrap();
            if let Some(track_element) = document.select(&selector).next() {
                selector = Selector::parse("div.tnum").unwrap();
                if let Some(track_number_element) = track_element.select(&selector).next() {
                    let track_number_text = track_number_element.text().collect::<Vec<_>>().join("");
                    if let Ok(tn) = track_number_text.trim().parse() {
                        track.track_number = Some(TrackNumber::Number(tn));
                    }
                }
            }
        }

        // Track total
        selector = Selector::parse("div.trk-row.play-trk").unwrap();
        track.track_total = Some(document.select(&selector).count() as u16);

        // Album art
        selector = Selector::parse("div.t-image img").unwrap();
        if let Some(art_url) = document.select(&selector).next().and_then(|e| e.value().attr("src")) {
            track.art = Some(art_url.to_owned());

            // Pre fetch album art since traxsource changed something
            if album_art {
                self.client.get(art_url).header("Referer", "https://www.traxsource.com/").send().ok();
            }
        }

        Ok(())
    }
}

impl AutotaggerSource for Traxsource {
    fn match_track(&mut self, info: &AudioFileInfo, config: &TaggerConfig) -> Result<Vec<TrackMatch>, Error> {
        // Search
        let query = format!("{} {}", info.artist()?, MatchingUtils::clean_title(info.title()?));
        let tracks = self.search_tracks(&query)?;
        Ok(MatchingUtils::match_track(&info, &tracks, &config, true))
    }

    fn extend_track(&mut self, track: &mut Track, config: &TaggerConfig) -> Result<(), Error> {
        Self::extend_track_traxsource(
            &self, 
            track, 
            config.any_tag_enabled(&supported_tags!(CatalogNumber, TrackNumber, AlbumArt, TrackTotal, AlbumArtist)),
            config.tag_enabled(SupportedTag::AlbumArt)    
        )?;
        Ok(())
    }

    
}

#[derive(Debug, Clone)]
pub struct TraxsourceBuilder;

impl AutotaggerSourceBuilder for TraxsourceBuilder {
    fn new() -> TraxsourceBuilder {
        TraxsourceBuilder
    }

    fn get_source(&mut self, _config: &TaggerConfig) -> Result<Box<dyn AutotaggerSource>, Error> {
        Ok(Box::new(Traxsource::new()))
    }

    fn info(&self) -> PlatformInfo {
        PlatformInfo {
            id: "traxsource".to_string(),
            name: "Traxsource".to_string(),
            description: "Overall more specialized in House".to_string(),
            icon: include_bytes!("../assets/traxsource.png"),
            max_threads: 1,
            version: "1.0.0".to_string(),
            custom_options: Default::default(),
            requires_auth: false,
            supported_tags: supported_tags!(Version, Artist, BPM, Key, Title, URL, Label, ReleaseDate, Genre, TrackId, Duration, Album, ReleaseId, CatalogNumber, AlbumArtist, TrackNumber, TrackTotal, AlbumArt)
        }
    }
}