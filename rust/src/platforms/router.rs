//! Platform ownership, startup destinations and per-instance navigation guards.
use serde_json::Value;
use url::Url;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Platform {
    Tixcraft,
    Kktix,
    Famiticket,
    Ibon,
    Kham,
    Ticketplus,
    Cityline,
    Melon,
    Hkticketing,
    Funone,
    Fansigo,
    FansigoSignin,
    Facebook,
}

fn belongs(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.'))
}

pub fn platform_for(address: &str) -> Option<Platform> {
    use Platform::*;
    let url = Url::parse(address).ok()?;
    if !(url.scheme() == "https"
        || (url.scheme() == "http" && url.host_str() == Some("tixcraft.com.localhost")))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let on = |domain| belongs(host, domain);
    Some(match host {
        "tixcraft.com.localhost" => Tixcraft, // Local benchmark, no credentials.
        _ if on("tixcraft.com")
            || on("indievox.com")
            || on("ticketmaster.sg")
            || on("ticketmaster.ph")
            || on("ticketmaster.com") =>
        {
            Tixcraft
        }
        _ if on("kktix.com") || on("kktix.cc") => Kktix,
        _ if on("famiticket.com.tw") => Famiticket,
        _ if on("ibon.com.tw") => Ibon,
        "tix.ctbcsports.com"
        | "tix.wdragons.com"
        | "guardians.fami.life"
        | "tix.fubonbraves.com" => Kham,
        _ if on("kham.com.tw") || on("ticket.com.tw") || host == "tickets.udnfunlife.com" => Kham,
        _ if on("ticketplus.com.tw") => Ticketplus,
        _ if on("cityline.com") || on("cityline.com.hk") => Cityline,
        _ if on("melon.com") => Melon,
        _ if on("hkticketing.com")
            || on("galaxymacau.com")
            || on("ticketek.com.au")
            || on("ticketek.com") =>
        {
            Hkticketing
        }
        "tickets.funone.io" => Funone,
        "go.fansi.me" => Fansigo,
        "fansidev.auth.ap-southeast-1.amazoncognito.com" => FansigoSignin,
        "www.facebook.com" if url.path() == "/login.php" && url.query().is_some() => Facebook,
        _ => return None,
    })
}

impl Platform {
    // Stage 11: these endpoints are handoffs, not further form actions.
    pub fn manual_checkout(self, address: &str) -> bool {
        let Ok(url) = Url::parse(address) else {
            return false;
        };
        let path = url.path().to_ascii_lowercase();
        match self {
            Self::Famiticket => path.contains("/payment/"),
            Self::Ibon | Self::Kham => {
                path.ends_with("/utk02/utk0206_.aspx")
                    || path
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .is_some_and(|s| s.starts_with("utk0206_"))
            }
            Self::Hkticketing => url
                .fragment()
                .is_some_and(|s| s.starts_with("/generateSeat")),
            Self::Cityline => path.contains("/shoppingbasket"),
            Self::Funone => path.contains("/purchase_checkout"),
            Self::Fansigo => {
                path.starts_with("/tickets/payment/checkout/")
                    || path.starts_with("/tickets/payment/orderresult/")
            }
            _ => false,
        }
    }
}

// Stage 2: keep the configured event as the return destination.
pub fn start_url(config: &Value) -> String {
    use Platform::*;
    let original = config["homepage"].as_str().unwrap_or("about:blank");
    let Some(site) = platform_for(original) else {
        return original.into();
    };
    let url = Url::parse(original).expect("validated URL");
    let host = url.host_str().unwrap_or_default();
    let configured = |field: &str| {
        config["accounts"][field]
            .as_str()
            .is_some_and(|v| !v.trim().is_empty())
    };
    let redirect = |base: &str, field: &str| {
        let mut destination = Url::parse(base).expect("constant login URL");
        destination.query_pairs_mut().append_pair(field, original);
        destination.to_string()
    };
    match site {
        Kktix if configured("kktix_account") && !url.path().contains("/users/sign_in") => {
            redirect("https://kktix.com/users/sign_in", "back_to")
        }
        Famiticket if configured("fami_account") => {
            "https://www.famiticket.com.tw/Home/User/SignIn".into()
        }
        Kham if belongs(host, "kham.com.tw") && configured("kham_account") => {
            "https://kham.com.tw/application/UTK13/UTK1306_.aspx".into()
        }
        Kham if belongs(host, "ticket.com.tw") && configured("ticket_account") => {
            "https://ticket.com.tw/application/utk13/utk1306_.aspx".into()
        }
        Kham if host == "tickets.udnfunlife.com" && configured("udn_account") => {
            "https://tickets.udnfunlife.com/application/UTK01/UTK0101_.aspx".into()
        }
        Ticketplus if configured("ticketplus_account") => "https://ticketplus.com.tw/".into(),
        Cityline if configured("cityline_account") && belongs(host, "cityline.com.hk") => {
            redirect("https://www.cityline.com.hk/Login.html", "targetUrl")
        }
        Cityline if configured("cityline_account") => {
            redirect("https://www.cityline.com/Login.html", "targetUrl")
        }
        Hkticketing if configured("hkticketing_account") && host == "hkt.hkticketing.com" => {
            "https://hkt.hkticketing.com/hant/#/login".into()
        }
        Hkticketing if configured("hkticketing_account") && belongs(host, "hkticketing.com") => {
            "https://premier.hkticketing.com/Secure/ShowLogin.aspx".into()
        }
        _ => original.into(),
    }
}

#[derive(Default)]
pub struct TicketplusGuard {
    pub completed: bool,
}

impl TicketplusGuard {
    pub fn ready(&mut self, address: &str) -> bool {
        if self.completed {
            let Ok(url) = Url::parse(address) else {
                return false;
            };
            let path = url.path().trim_end_matches('/');
            if path.starts_with("/activity/") && path.split('/').count() == 3 {
                self.completed = false;
            }
        }
        !self.completed
    }
}

#[cfg(test)]
mod tests {
    use super::{Platform::*, *};
    use serde_json::json;

    #[test]
    fn platform_family_hosts() {
        for (host, expected) in [
            ("kktix.cc", Kktix),
            ("events.kktix.com", Kktix),
            ("ticket.ibon.com.tw", Ibon),
            ("huiwan.ibon.com.tw", Ibon),
            ("tour.ibon.com.tw", Ibon),
            ("orders.ibon.com.tw", Ibon),
            ("www.famiticket.com.tw", Famiticket),
            ("ticketplus.com.tw", Ticketplus),
            ("kham.com.tw", Kham),
            ("ticket.com.tw", Kham),
            ("tickets.udnfunlife.com", Kham),
            ("tix.ctbcsports.com", Kham),
            ("tix.wdragons.com", Kham),
            ("guardians.fami.life", Kham),
            ("tix.fubonbraves.com", Kham),
            ("hkt.hkticketing.com", Hkticketing),
            ("premier.hkticketing.com", Hkticketing),
            ("ticketing.galaxymacau.com", Hkticketing),
            ("premier.ticketek.com.au", Hkticketing),
            ("tkglobal.melon.com", Melon),
            ("venue.cityline.com.hk", Cityline),
            ("www.cityline.com", Cityline),
            ("tickets.funone.io", Funone),
            ("go.fansi.me", Fansigo),
            (
                "fansidev.auth.ap-southeast-1.amazoncognito.com",
                FansigoSignin,
            ),
            ("www.facebook.com/login.php?next=", Facebook),
            ("www.indievox.com", Tixcraft),
            ("teamear.tixcraft.com", Tixcraft),
            ("ticketmaster.sg", Tixcraft),
            ("www.ticketmaster.ph", Tixcraft),
        ] {
            assert_eq!(
                platform_for(&format!("https://{host}/")),
                Some(expected),
                "{host}"
            );
        }
        for url in [
            "https://other.test/?back_to=kktix.com",
            "https://notkktix.cc/",
            "https://ticket.ibon.com.tw.invalid/",
            "https://www.facebook.com/",
            "http://www.facebook.com/login.php?a",
            "http://kktix.com/users/sign_in",
            "https://tixcraft.com@other.test/",
            "https://other.test/?next=go.fansi.me",
            "about:blank",
            "file:///melon.com",
        ] {
            assert_eq!(platform_for(url), None, "{url}");
        }
    }

    #[test]
    fn checkout_routes() {
        for url in [
            "https://www.famiticket.com.tw/Payment/mock",
            "https://orders.ibon.com.tw/application/UTK02/UTK0206_.aspx",
            "https://tix.wdragons.com/UTK0206_02",
            "https://venue.cityline.com.hk/shoppingBasket",
            "https://hkt.hkticketing.com/hant/#/generateSeat",
            "https://tickets.funone.io/purchase_checkout/1",
            "https://go.fansi.me/tickets/payment/checkout/1",
        ] {
            assert!(platform_for(url).unwrap().manual_checkout(url), "{url}");
        }
        assert!(!Cityline.manual_checkout("https://www.cityline.com/?next=/shoppingBasket"));
    }

    #[test]
    fn login_destination_and_completion_guard() {
        let target = "https://shows.cityline.com.hk/event?id=99&lang=zh";
        let cfg = json!({"homepage": target, "accounts":{"cityline_account":"demo"}});
        let url = Url::parse(&start_url(&cfg)).unwrap();
        assert_eq!(url.host_str(), Some("www.cityline.com.hk"));
        assert_eq!(url.query_pairs().next().unwrap().1, target);
        assert_eq!(start_url(&json!({"homepage":target})), target);
        let mut guard = TicketplusGuard { completed: true };
        assert!(!guard.ready("https://ticketplus.com.tw/confirm/one/two?next=/activity/x"));
        assert!(guard.ready("https://ticketplus.com.tw/activity/next/"));
    }
}
