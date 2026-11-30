//! The app's public "capability card" in the DericBI ecosystem contract (`dericbi.ecosystem/1`): who it is and what it
//! offers, so a DericBI system on the same computer can list it. Fixed text only: no business data, no licence
//! details, nothing that needs a login, and relative paths only (the format is described in docs/ECOSYSTEM.md of the
//! CRM and BRE projects). Served before the licence gate on purpose: it says nothing about the business, and an
//! unlicensed copy should still be able to say what it is.

/// The three addresses the other systems look at (same as every DericBI system).
pub fn is_card_path(path: &str) -> bool {
    matches!(
        path,
        "/api/ecosystem/card" | "/.well-known/dericbi.json" | "/dericbi.json"
    )
}

/// The card as JSON text. The version is this build's own, so it can never drift from the app.
pub fn card_json() -> String {
    concat!(
        r#"{"contract":"dericbi.ecosystem/1","id":"smepro","name":"DericBI smePro","version":""#,
        env!("CARGO_PKG_VERSION"),
        r#"","role":"runs a small business: point of sale, stock with batches, customers, expenses and reports","#,
        r#""offers":["sales.pos","stock","customers","expenses","reports","backup"],"accepts":["import.xlsx"]}"#,
    )
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_card_addresses_are_recognised_and_nothing_else() {
        assert!(is_card_path("/api/ecosystem/card"));
        assert!(is_card_path("/.well-known/dericbi.json"));
        assert!(is_card_path("/dericbi.json"));
        assert!(!is_card_path("/api/sales"));
        assert!(!is_card_path("/api/ecosystem/card/extra"));
        assert!(!is_card_path("/licence/status"));
    }

    #[test]
    fn the_card_is_valid_json_in_the_contract_with_a_version_and_no_business_data() {
        let v: serde_json::Value =
            serde_json::from_str(&card_json()).expect("the card must be valid JSON");
        assert_eq!(v["contract"], "dericbi.ecosystem/1");
        assert_eq!(v["id"], "smepro");
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert!(v["offers"]
            .as_array()
            .map(|a| !a.is_empty() && a.iter().all(|x| x.is_string()))
            .unwrap_or(false));
        let text = card_json();
        assert!(
            !text.contains("http://") && !text.contains("https://"),
            "relative paths only, no addresses"
        );
    }
}
