// SPDX-License-Identifier: GPL-3.0-or-later
//! Tells another service of the next event: one form POST per listing.
use super::{Upcoming, When};
use crate::config::{ConfigResult, Endpoint, Environment};
use reqwest::Client;
use std::time::Duration;

pub struct Publisher {
    client: Client,
    url: Endpoint,
    token: String,
}

impl Publisher {
    pub fn parse<F: Fn(&str) -> Option<String>>(
        env: &Environment<F>,
    ) -> ConfigResult<Option<Self>> {
        match (
            env.optional::<Endpoint>("EVENTS_PUBLISH_URL")?,
            env.value("EVENTS_PUBLISH_TOKEN"),
        ) {
            (None, None) => Ok(None),
            (Some(url), Some(token)) => {
                let client = Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(5))
                    .build()
                    .map_err(|_| "Could not initialize the event publishing HTTP client")?;
                Ok(Some(Self { client, url, token }))
            }
            _ => Err("Set both EVENTS_PUBLISH_URL and EVENTS_PUBLISH_TOKEN".into()),
        }
    }

    pub async fn publish(&self, next: Option<&Upcoming>) -> Result<(), &'static str> {
        let mut form = fields(next);
        form.push(("token", self.token.clone()));
        let response = self
            .client
            .post(self.url.url())
            .form(&form)
            .send()
            .await
            .map_err(|_| "HTTP request failed")?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err("the service refused the event")
        }
    }
}

/// `state=none`, `state=running&signed_up=N` or
/// `state=scheduled&start=<Unix seconds>&signed_up=N`.
fn fields(next: Option<&Upcoming>) -> Vec<(&'static str, String)> {
    let Some(next) = next else {
        return vec![("state", "none".into())];
    };
    let mut form = match next.when {
        When::Running => vec![("state", "running".into())],
        When::Starts(start) => vec![("state", "scheduled".into()), ("start", start.to_string())],
    };
    form.push(("signed_up", next.signed_up.to_string()));
    form
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    fn upcoming(when: When) -> Upcoming {
        Upcoming {
            name: "Game night".into(),
            when,
            signed_up: 12,
        }
    }

    /// The body the service received, and what the publisher made of `status`.
    async fn publish(next: Option<&Upcoming>, status: &str) -> (Result<(), &'static str>, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/event", listener.local_addr().unwrap());
        let response =
            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let head = String::from_utf8(request).unwrap().to_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let _ = stream.write_all(response.as_bytes());
            String::from_utf8(body).unwrap()
        });
        let publisher = Publisher::parse(&Environment::new(|key| match key {
            "EVENTS_PUBLISH_URL" => Some(url.clone()),
            "EVENTS_PUBLISH_TOKEN" => Some("se cret".into()),
            _ => None,
        }))
        .unwrap()
        .unwrap();
        (publisher.publish(next).await, server.join().unwrap())
    }

    #[tokio::test]
    async fn each_state_is_one_form_with_the_token() {
        let (result, body) = publish(None, "204 No Content").await;
        assert_eq!(
            (result, body.as_str()),
            (Ok(()), "state=none&token=se+cret")
        );
        let (_, body) = publish(Some(&upcoming(When::Running)), "204 No Content").await;
        assert_eq!(body, "state=running&signed_up=12&token=se+cret");
        let (_, body) = publish(Some(&upcoming(When::Starts(1798912800))), "204 No Content").await;
        assert_eq!(
            body,
            "state=scheduled&start=1798912800&signed_up=12&token=se+cret"
        );
    }

    #[tokio::test]
    async fn a_refusal_and_a_redirect_are_failures() {
        assert!(publish(None, "403 Forbidden").await.0.is_err());
        assert!(
            publish(None, "302 Found\r\nLocation: http://127.0.0.1:1/")
                .await
                .0
                .is_err()
        );
    }

    #[test]
    fn the_address_and_the_token_come_together() {
        let parse = |url: Option<&str>, token: Option<&str>| {
            Publisher::parse(&Environment::new(|key| match key {
                "EVENTS_PUBLISH_URL" => url.map(str::to_owned),
                "EVENTS_PUBLISH_TOKEN" => token.map(str::to_owned),
                _ => None,
            }))
        };
        assert!(parse(None, None).unwrap().is_none());
        assert!(parse(Some("https://example.com/e"), None).is_err());
        assert!(parse(None, Some("secret")).is_err());
        assert!(parse(Some("http://example.com/e"), Some("secret")).is_err());
    }
}
