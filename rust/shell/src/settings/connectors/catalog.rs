pub(super) struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub url: &'static str,
    pub docs: &'static str,
}

pub(super) const PRESETS: &[Preset] = &[
    Preset {
        id: "supabase",
        name: "Supabase",
        category: "popular",
        description: "Query Postgres, manage projects, and deploy Edge Functions.",
        url: "https://mcp.supabase.com/mcp",
        docs: "https://supabase.com/docs/guides/ai-tools/mcp",
    },
    Preset {
        id: "vercel",
        name: "Vercel",
        category: "popular",
        description: "Manage projects and deployments, and read deployment logs.",
        url: "https://mcp.vercel.com/",
        docs: "https://vercel.com/docs/agent-resources/vercel-mcp",
    },
    Preset {
        id: "workos",
        name: "WorkOS",
        category: "developer",
        description: "Manage users, organizations, SSO, and AuthKit in your dashboard.",
        url: "https://mcp.workos.com/mcp",
        docs: "https://workos.com/docs/mcp",
    },
    Preset {
        id: "convex",
        name: "Convex",
        category: "developer",
        description: "Start Convex apps and get setup and scaling guidance.",
        url: "https://mcp.convex.dev/mcp",
        docs: "https://docs.convex.dev/ai/overview",
    },
    Preset {
        id: "cloudflare",
        name: "Cloudflare",
        category: "developer",
        description: "Build with Workers, KV, R2, and D1 on your account.",
        url: "https://bindings.mcp.cloudflare.com/mcp",
        docs: "https://developers.cloudflare.com/agents/model-context-protocol/cloudflare/servers-for-cloudflare/",
    },
    Preset {
        id: "slack",
        name: "Slack",
        category: "popular",
        description: "Search, read, and post in your workspace. Needs your own Slack app.",
        url: "https://mcp.slack.com/mcp",
        docs: "https://docs.slack.dev/ai/slack-mcp-server/",
    },
    Preset {
        id: "linear",
        name: "Linear",
        category: "popular",
        description: "Find, create, and update issues, projects, and comments.",
        url: "https://mcp.linear.app/mcp",
        docs: "https://linear.app/docs/mcp",
    },
    Preset {
        id: "notion",
        name: "Notion",
        category: "popular",
        description: "Search, read, and edit pages and databases.",
        url: "https://mcp.notion.com/mcp",
        docs: "https://developers.notion.com/guides/mcp/overview",
    },
    Preset {
        id: "sentry",
        name: "Sentry",
        category: "developer",
        description: "Investigate errors, issues, and releases.",
        url: "https://mcp.sentry.dev/mcp",
        docs: "https://mcp.sentry.dev/",
    },
    Preset {
        id: "stripe",
        name: "Stripe",
        category: "popular",
        description: "Work with customers, payments, and Stripe docs.",
        url: "https://mcp.stripe.com/",
        docs: "https://docs.stripe.com/mcp",
    },
    Preset {
        id: "neon",
        name: "Neon",
        category: "developer",
        description: "Manage serverless Postgres projects and branches.",
        url: "https://mcp.neon.tech/mcp",
        docs: "https://neon.com/docs/ai/neon-mcp-server",
    },
    Preset {
        id: "atlassian",
        name: "Atlassian",
        category: "productivity",
        description: "Work with Jira issues and Confluence pages.",
        url: "https://mcp.atlassian.com/v1/mcp",
        docs: "https://www.atlassian.com/platform/rovo-mcp",
    },
    Preset {
        id: "todoist",
        name: "Todoist",
        category: "productivity",
        description: "Find, add, and complete tasks and projects.",
        url: "https://ai.todoist.net/mcp",
        docs: "https://github.com/Doist/todoist-mcp",
    },
    Preset {
        id: "posthog",
        name: "PostHog",
        category: "developer",
        description: "Query product analytics, feature flags, and errors.",
        url: "https://mcp.posthog.com/mcp",
        docs: "https://posthog.com/docs/model-context-protocol",
    },
    Preset {
        id: "netlify",
        name: "Netlify",
        category: "developer",
        description: "Create, deploy, and manage Netlify sites.",
        url: "https://netlify-mcp.netlify.app/mcp",
        docs: "https://docs.netlify.com/build/build-with-ai/agent-setup-guides/agent-setup-overview/",
    },
    Preset {
        id: "railway",
        name: "Railway",
        category: "developer",
        description: "Deploy and manage Railway projects and services.",
        url: "https://mcp.railway.com/",
        docs: "https://docs.railway.com/ai/mcp-server",
    },
    Preset {
        id: "prisma",
        name: "Prisma",
        category: "developer",
        description: "Manage Prisma Postgres databases and backups.",
        url: "https://mcp.prisma.io/mcp",
        docs: "https://www.prisma.io/docs/ai/tools/mcp-server",
    },
    Preset {
        id: "huggingface",
        name: "Hugging Face",
        category: "developer",
        description: "Search models, datasets, Spaces, and papers.",
        url: "https://huggingface.co/mcp",
        docs: "https://huggingface.co/docs/hub/agents-mcp",
    },
];

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

pub(super) fn loopback(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| is_loopback(&url))
}

pub(super) fn normalize(raw: &str) -> Result<(String, String), &'static str> {
    let raw = raw.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'));
    if raw.is_empty() {
        return Err("required");
    }
    if raw.encode_utf16().count() > 2048 {
        return Err("too-long");
    }
    let mut url = url::Url::parse(raw).map_err(|_| "invalid")?;
    let local = url.scheme() == "http" && is_loopback(&url);
    if url.scheme() != "https" && !local {
        return Err("https-required");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("credentials");
    }
    let host = url.host_str().ok_or("invalid")?;
    if !local && !host.contains('.') {
        return Err("public-host");
    }
    let name = ["mcp.", "api.", "www."]
        .iter()
        .find_map(|prefix| host.strip_prefix(prefix))
        .unwrap_or(host)
        .chars()
        .take(60)
        .collect();
    url.set_fragment(None);
    Ok((url.to_string(), name))
}
