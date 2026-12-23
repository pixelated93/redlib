
#![allow(clippy::cmp_owned)]
use crate::utils::{self, catch_random, error, filter_posts, format_num, format_url, get_filters, param, redirect, setting, setting_or_default, template, val, Post, Preferences};
use crate::{
	client::json,
	server::RequestExt,
	subreddit::{can_access_quarantine, quarantine},
};
use askama::Template;
use hyper::{Body, Request, Response};
use regex::Regex;
use std::sync::LazyLock;
use url::form_urlencoded;

// STRUCTS
struct SearchParams {
	q: String,
	sort: String,
	t: String,
	before: String,
	after: String,
	restrict_sr: String,
	typed: String,
}

struct Subreddit {
	name: String,
	url: String,
	icon: String,
	description: String,
	subscribers: (String, String),
}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchTemplate {
	posts: Vec<Post>,
	subreddits: Vec<Subreddit>,
	sub: String,
	params: SearchParams,
	prefs: Preferences,
	url: String,
	is_filtered: bool,
	all_posts_filtered: bool,
	all_posts_hidden_nsfw: bool,
	no_posts: bool,
}

static REDDIT_URL_MATCH: LazyLock<Regex> =
	LazyLock::new(|| Regex::new(r"^https?://([^\./]+\.)*reddit.com/").unwrap());

// SERVICES
pub async fn find(req: Request<Body>) -> Result<Response<Body>, String> {
	let search_nsfw = setting_or_default(&req, "search_nsfw", "sfw".to_string());

	let sub = req.param("sub").unwrap_or_default();

	// Popular and All are feeds, not real subreddits. Reddit's search
	// endpoint for these feeds is the global /search endpoint.
	let global_feed = sub == "popular" || sub == "all";

	let nsfw_results = if search_nsfw != "sfw" && !utils::sfw_only() {
		"&include_over_18=on"
	} else {
		""
	};

	let uri_path = if global_feed {
		"/search".to_string()
	} else {
		req.uri().path().replace("+", "%2B")
	};

	// Do not send restrict_sr when searching from Popular or All.
	let query_pairs = form_urlencoded::parse(
		req.uri().query().unwrap_or_default().as_bytes(),
	)
	.filter(|(key, _)| !(global_feed && key == "restrict_sr"))
	.map(|(key, value)| (key.into_owned(), value.into_owned()))
	.collect::<Vec<_>>();

	let query_string = form_urlencoded::Serializer::new(String::new())
		.extend_pairs(query_pairs)
		.finish();

	let path = format!("{}.json?{}{}&raw_json=1", uri_path, query_string, nsfw_results);

	let mut query = param(&path, "q").unwrap_or_default();
	query = REDDIT_URL_MATCH.replace(&query, "").to_string();

	if query.is_empty() {
		return Ok(redirect("/"));
	}

	if query.starts_with("r/") || query.starts_with("user/") {
		return Ok(redirect(&format!("/{query}")));
	}

	if query.starts_with("R/") {
		return Ok(redirect(&format!("/r{}", &query[1..])));
	}

	if query.starts_with("u/") || query.starts_with("U/") {
		return Ok(redirect(&format!("/user{}", &query[1..])));
	}

	let quarantined = can_access_quarantine(&req, &sub);

	if let Ok(random) = catch_random(&sub, "/find").await {
		return Ok(random);
	}

	let typed = param(&path, "type").unwrap_or_default();
	let sort = param(&path, "sort").unwrap_or_else(|| "relevance".to_string());
	let filters = get_filters(&req);

	let subreddits = if param(&path, "restrict_sr").is_none() {
		let mut subreddits = search_subreddits(&query, &typed).await;
		subreddits.retain(|s| !filters.contains(s.name.as_str()));
		subreddits
	} else {
		Vec::new()
	};

	let url = String::from(req.uri().path_and_query().map_or("", |val| val.as_str()));

	if sub.split('+').all(|s| filters.contains(s)) {
		Ok(template(&SearchTemplate {
			posts: Vec::new(),
			subreddits,
			sub,
			params: SearchParams {
				q: query.replace('"', "&quot;"),
				sort,
				t: param(&path, "t").unwrap_or_default(),
				before: param(&path, "after").unwrap_or_default(),
				after: String::new(),
				restrict_sr: param(&path, "restrict_sr").unwrap_or_default(),
				typed,
			},
			prefs: Preferences::new(&req),
			url,
			is_filtered: true,
			all_posts_filtered: false,
			all_posts_hidden_nsfw: false,
			no_posts: false,
		}))
	} else {
		match Post::fetch(&path, quarantined).await {
			Ok((mut posts, after)) => {
				// Apply the user's search-content preference.
				if !utils::sfw_only() {
					match search_nsfw.as_str() {
						"sfw" => posts.retain(|post| !post.flags.nsfw),
						"nsfw" => posts.retain(|post| post.flags.nsfw),
						"all" => {}
						_ => posts.retain(|post| !post.flags.nsfw),
					}
				} else {
					// The server's SFW-only setting always takes priority.
					posts.retain(|post| !post.flags.nsfw);
				}

				let (_, all_posts_filtered) = filter_posts(&mut posts, &filters);
				let no_posts = posts.is_empty();

				// NSFW-only search is allowed to display NSFW results even
				// when the separate global Show NSFW posts setting is off.
				let all_posts_hidden_nsfw = !no_posts
					&& posts.iter().all(|p| p.flags.nsfw)
					&& setting(&req, "show_nsfw") != "on"
					&& search_nsfw != "nsfw";

				Ok(template(&SearchTemplate {
					posts,
					subreddits,
					sub,
					params: SearchParams {
						q: query.replace('"', "&quot;"),
						sort,
						t: param(&path, "t").unwrap_or_default(),
						before: param(&path, "after").unwrap_or_default(),
						after,
						restrict_sr: param(&path, "restrict_sr").unwrap_or_default(),
						typed,
					},
					prefs: Preferences::new(&req),
					url,
					is_filtered: false,
					all_posts_filtered,
					all_posts_hidden_nsfw,
					no_posts,
				}))
			}
			Err(msg) => {
				if msg == "quarantined" || msg == "gated" {
					Ok(quarantine(&req, sub, &msg))
				} else {
					error(req, &msg).await
				}
			}
		}
	}
}

async fn search_subreddits(q: &str, typed: &str) -> Vec<Subreddit> {
	let limit = if typed == "sr_user" { "50" } else { "3" };
	let subreddit_search_path =
		format!("/subreddits/search.json?q={}&limit={limit}", q.replace(' ', "+"));

	json(subreddit_search_path, false).await.unwrap_or_default()["data"]["children"]
		.as_array()
		.map(ToOwned::to_owned)
		.unwrap_or_default()
		.iter()
		.map(|subreddit| {
			let icon = subreddit["data"]["community_icon"]
				.as_str()
				.map_or_else(|| val(subreddit, "icon_img"), ToString::to_string);

			Subreddit {
				name: val(subreddit, "display_name"),
				url: val(subreddit, "url"),
				icon: format_url(&icon),
				description: val(subreddit, "public_description"),
				subscribers: format_num(
					subreddit["data"]["subscribers"].as_f64().unwrap_or_default() as i64,
				),
			}
		})
		.collect::<Vec<Subreddit>>()
}
