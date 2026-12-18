//! `teams-probe files-caps`: which parts of the Graph files API this account may use (spec 7.2).
//! The report holds capability names and outcomes only; no token, id, name, URL or tenant.

use std::path::Path;

use files::probe::{
    ProbeReport, TokenClaims, claims_from_jwt, render_json, render_markdown, run_read, run_scratch,
};
use files::send::{FILES_SCOPE_NAME, SITES_SCOPE_NAME, SessionSend};
use session::{App, Scope, Session};

use crate::BoxedResult;

const CANDIDATE_SCOPES: [&str; 3] = [FILES_SCOPE_NAME, SITES_SCOPE_NAME, "Sites.ReadWrite.All"];

/// One claim set for all tokens: the union of their scopes.
fn merge(parts: Vec<TokenClaims>) -> Option<TokenClaims> {
    let mut parts = parts.into_iter();
    let mut merged = parts.next()?;
    for part in parts {
        for scope in part.scopes {
            if !merged.scopes.contains(&scope) {
                merged.scopes.push(scope);
            }
        }
    }
    Some(merged)
}

pub async fn run(session: &Session, scratch: bool, out: &Path) -> BoxedResult<()> {
    let mut names = Vec::new();
    let mut claims = Vec::new();
    for name in CANDIDATE_SCOPES {
        let token = session
            .access_token(App::Teams, &Scope::graph(name), false)
            .await;
        // Only the payload is read; the token itself is dropped here and never printed.
        let parsed = token.ok().and_then(|token| claims_from_jwt(&token).ok());
        names.push((name.to_owned(), parsed.is_some()));
        claims.extend(parsed);
    }
    let Some(claims) = merge(claims) else {
        return Err("no Graph token for any candidate scope name".into());
    };
    let got = |name: &str| names.iter().any(|(n, ok)| n == name && *ok);
    let files_name = CANDIDATE_SCOPES
        .into_iter()
        .find(|name| got(name))
        .unwrap_or(FILES_SCOPE_NAME);
    let sites_name = [SITES_SCOPE_NAME, "Sites.ReadWrite.All"]
        .into_iter()
        .find(|name| got(name))
        .unwrap_or(files_name);
    let send = SessionSend::new(session.clone(), files_name).with_sites_scope(sites_name);

    let mut results = run_read(&send).await;
    if scratch {
        results.extend(run_scratch(&send).await);
    }
    let report = ProbeReport::new(&claims, names, results, scratch);
    std::fs::create_dir_all(out)?;
    let (json, markdown) = (out.join("files-caps.json"), out.join("files-caps.md"));
    std::fs::write(&json, render_json(&report))?;
    std::fs::write(&markdown, render_markdown(&report))?;
    if report.scratch_file_remains() {
        eprintln!(
            "WARNING: the scratch file rusty-teams-probe-*.txt could not be deleted; remove it from the OneDrive root by hand"
        );
    }
    println!("{}", render_markdown(&report));
    eprintln!("wrote {} and {}", json.display(), markdown.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(scopes: &[&str]) -> TokenClaims {
        TokenClaims {
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            audience: "graph".into(),
            app_id: None,
        }
    }

    #[test]
    fn merged_claims_are_the_union_of_scopes_without_duplicates() {
        let merged = merge(vec![claims(&["A", "B"]), claims(&["B", "C"])]).unwrap();
        assert_eq!(merged.scopes, ["A", "B", "C"]);
        assert!(merge(Vec::new()).is_none());
    }
}
