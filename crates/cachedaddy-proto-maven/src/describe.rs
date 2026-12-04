//! How clients use a Maven cache (the docs, *Maven*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "Maven repository".to_owned(),
        reference: "ecosystems/maven",
        clients: vec![
            ClientSetting::in_file(
                "Maven, in <mirrors>",
                "~/.m2/settings.xml",
                format!(
                    "<mirror>\n  <id>cache</id>\n  <mirrorOf>central</mirrorOf>\n  \
                     <url>{url}</url>\n</mirror>"
                ),
            ),
            ClientSetting::new(
                "Gradle",
                format!("repositories {{ maven {{ url = uri(\"{url}\") }} }}"),
            ),
        ],
        credentials: vec![
            ClientSetting::in_file(
                "Maven, in <servers>",
                "~/.m2/settings.xml",
                "<server>\n  <id>cache</id>\n  <username>ci</username>\n  \
                 <password>$TOKEN</password>\n</server>",
            ),
            ClientSetting::new(
                "Gradle",
                "credentials { username = \"ci\"; password = \"$TOKEN\" }",
            ),
        ],
        paths: vec![
            ApiPath::read(
                "/{group}/{artifact}/{version}/{file}",
                "An artefact, its checksum or signature; `{group}` is the groupId as directories",
            ),
            ApiPath::read(
                "/{group}/{artifact}/maven-metadata.xml",
                "An artifact's versions",
            ),
        ],
    }
}
