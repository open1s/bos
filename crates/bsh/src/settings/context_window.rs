//! Guessing a model's context window when neither settings nor the provider
//! named one.
//!
//! Families are read by generation, not by name alone: `glm-5` and `glm-4.5`
//! share no window, and the ids providers accept today (`claude-opus-4-6`,
//! `kimi-k3`, `deepseek-v4`, `gpt-5.4`) carry that generation after the family
//! word. A provider that declares a window in `GET /models` still wins:
//! detection only fills in what nothing more authoritative said.

/// The context window a model identifier implies, when it is recognisable.
///
/// An explicit capacity in the identifier (`32k`, `128k`, `1m`) wins over the
/// family table, so proxied or dated variants keep their own size.
pub(crate) fn detect(model_id: &str) -> Option<u32> {
    let id = model_id.trim().to_ascii_lowercase();
    if id.is_empty() {
        return None;
    }
    let bare = id.rsplit('/').next().unwrap_or(&id);
    if let Some(capacity) = explicit_capacity(bare) {
        return Some(capacity);
    }
    // Most specific family first: `deepseek-r1-distill-qwen` is a DeepSeek
    // window, and `llama-3.1-nemotron` is NVIDIA's, not Meta's.
    openai(bare)
        .or_else(|| anthropic(bare))
        .or_else(|| google(bare))
        .or_else(|| deepseek(bare))
        .or_else(|| qwen(bare))
        .or_else(|| moonshot(bare))
        .or_else(|| zhipu(bare))
        .or_else(|| xai(bare))
        .or_else(|| nvidia(bare))
        .or_else(|| meta(bare))
        .or_else(|| mistral(bare))
        .or_else(|| cohere(bare))
        .or_else(|| microsoft(bare))
        .or_else(|| amazon(bare))
        .or_else(|| minimax(bare))
        .or_else(|| bytedance(bare))
        .or_else(|| tencent(bare))
        .or_else(|| xiaomi(bare))
        .or_else(|| inclusion(bare))
}

fn openai(id: &str) -> Option<u32> {
    if id.contains("gpt-4.1") {
        return Some(1_047_576);
    }
    if ["gpt-4o", "gpt-4.5", "gpt-4-turbo", "chatgpt-4o"]
        .iter()
        .any(|name| id.contains(name))
    {
        return Some(128_000);
    }
    if id.contains("gpt-4-32k") {
        return Some(32_768);
    }
    if id == "gpt-4" || id.starts_with("gpt-4-") || id.starts_with("gpt-4.") {
        return Some(8_192);
    }
    if id.starts_with("gpt-3.5") {
        return Some(if id.contains("instruct") {
            4_096
        } else {
            16_385
        });
    }
    if id.contains("gpt-oss") {
        return Some(131_072);
    }
    let modern = [
        "gpt-5",
        "gpt-6",
        "gpt-astra",
        "gpt-latest",
        "gpt-chat-latest",
        "gpt-sol-latest",
        "gpt-luna-latest",
        "gpt-terra-latest",
    ];
    if modern.iter().any(|name| id.contains(name)) {
        let generation = generation_after(id, "gpt-");
        if id.contains("image") || id.contains("search") {
            return Some(272_000);
        }
        if id.contains("instant") {
            return Some(128_000);
        }
        if id.contains("chat-latest") {
            return Some(if generation.is_some() {
                128_000
            } else {
                400_000
            });
        }
        if id.contains("realtime") {
            return Some(128_000);
        }
        if since(generation, 5, 4) {
            let small = id.contains("-mini") || id.contains("-nano") || id.contains("cyber");
            return Some(if small { 400_000 } else { 1_050_000 });
        }
        if generation == Some((5, 3)) && id.contains("spark") {
            return Some(128_000);
        }
        if since(generation, 5, 0) {
            return Some(400_000);
        }
        if ["astra-latest", "gpt-latest", "sol-latest"]
            .iter()
            .any(|name| id.contains(name))
        {
            return Some(922_000);
        }
        if id.contains("luna-latest") || id.contains("terra-latest") {
            return Some(1_050_000);
        }
        return Some(400_000);
    }
    if id.starts_with("o1") || id.starts_with("o3") || id.starts_with("o4") {
        let small = id.contains("o1-mini") || id.contains("o1-preview");
        return Some(if small { 128_000 } else { 200_000 });
    }
    if id.starts_with("gpt-image") {
        return Some(if id.contains("image-2") {
            272_000
        } else {
            128_000
        });
    }
    if id.starts_with("gpt-audio") || id.starts_with("gpt-realtime") {
        return Some(128_000);
    }
    None
}

fn anthropic(id: &str) -> Option<u32> {
    if !id.contains("claude") {
        return None;
    }
    if id.contains("claude-2") || id.contains("claude-instant") {
        return Some(100_000);
    }
    let generation = [
        "claude-opus-",
        "claude-sonnet-",
        "claude-haiku-",
        "claude-fable-",
        "claude-mythos-",
        "claude-",
    ]
    .iter()
    .find_map(|tier| generation_after(id, tier));
    if since(generation, 4, 6) || id.contains("latest") {
        return Some(1_000_000);
    }
    Some(200_000)
}

fn google(id: &str) -> Option<u32> {
    if id.contains("gemini") {
        if id.contains("gemini-1.0") {
            return Some(32_768);
        }
        if id.contains("live") || id.contains("robotics") || id.contains("computer-use") {
            return Some(if id.contains("computer-use") {
                128_000
            } else {
                131_072
            });
        }
        if id.contains("banana") || id.contains("omni") {
            return Some(131_072);
        }
        if id.contains("image") {
            let newer = id.contains("3.1-") || id.contains("3.8");
            return Some(if newer { 131_072 } else { 65_536 });
        }
        if id.contains("-tts") {
            return Some(32_768);
        }
        return Some(1_048_576);
    }
    if id.contains("gemma") {
        if id.contains("gemma-4") || id.contains("gemma4") {
            let small = parameters_b(id).is_some_and(|size| size <= 12.0)
                || id.contains("e2b")
                || id.contains("e4b");
            return Some(if small { 32_768 } else { 262_144 });
        }
        if id.contains("gemma-3") || id.contains("gemma3") {
            return Some(131_072);
        }
        if id.contains("gemma-2") || id.contains("gemma2") {
            return Some(8_192);
        }
        return Some(131_072);
    }
    None
}

fn deepseek(id: &str) -> Option<u32> {
    if !id.contains("deepseek") {
        return None;
    }
    if id.contains("distill") {
        return Some(32_768);
    }
    let modern = [
        "deepseek-v4",
        "deepseek-v-4",
        "deepseek-flash",
        "deepseek-pro",
        "deepseek-latest",
    ];
    if modern.iter().any(|name| id.contains(name)) {
        return Some(1_048_576);
    }
    if id.contains("r1-0528-qwen3") {
        return Some(128_000);
    }
    if id.contains("v3") || id.contains("r1-0528") || id.contains("chat-v") {
        return Some(163_840);
    }
    // The hosted aliases both point at a V3-class model.
    if id.contains("deepseek-chat") || id.contains("deepseek-reasoner") {
        return Some(163_840);
    }
    Some(128_000)
}

fn qwen(id: &str) -> Option<u32> {
    if id.starts_with("qwq") {
        return Some(32_768);
    }
    if !id.contains("qwen") {
        return None;
    }
    if id.contains("qwen-long") {
        return Some(10_000_000);
    }
    let generation = generation_after(id, "qwen").or_else(|| generation_after(id, "qwen-"));
    let Some(generation) = generation else {
        if id.contains("mt-") {
            return Some(16_384);
        }
        if ["plus", "turbo", "flash"].iter().any(|n| id.contains(n)) {
            return Some(1_000_000);
        }
        if id.contains("max") {
            return Some(32_768);
        }
        return Some(1_000_000);
    };
    if generation >= (4, 0) {
        return Some(1_048_576);
    }
    if generation >= (3, 5) {
        if id.contains("omni") || id.contains("-vl") {
            return Some(262_144);
        }
        if ["flash", "plus", "turbo", "max"]
            .iter()
            .any(|n| id.contains(n))
        {
            return Some(1_000_000);
        }
        if parameters_b(id).is_some_and(|size| size <= 2.0) {
            return Some(32_768);
        }
        return Some(262_144);
    }
    if generation >= (3, 0) {
        if id.contains("omni") || id.contains("asr") {
            return Some(65_536);
        }
        if ["flash", "plus", "turbo"].iter().any(|n| id.contains(n)) {
            return Some(if id.contains("-vl") {
                262_144
            } else {
                1_000_000
            });
        }
        if id.contains("-vl") {
            return Some(262_144);
        }
        if ["coder", "next", "2507", "max"]
            .iter()
            .any(|n| id.contains(n))
        {
            return Some(262_144);
        }
        if id.contains("235b") {
            return Some(128_000);
        }
        return Some(40_960);
    }
    Some(32_768)
}

fn moonshot(id: &str) -> Option<u32> {
    if !id.contains("kimi") && !id.contains("moonshot") {
        return None;
    }
    if let Some(generation) = generation_after(id, "kimi-k") {
        if generation >= (2, 8) {
            return Some(1_048_576);
        }
        if generation >= (2, 0) {
            // `kimi-k2` and `kimi-k2-instruct` are the original 128k release;
            // the dated and thinking revisions widened it.
            let anchored = ["0905", "thinking", "pro"].iter().any(|n| id.contains(n));
            return Some(if generation == (2, 0) && !anchored {
                131_072
            } else {
                262_144
            });
        }
    }
    Some(if id.contains("latest") {
        1_048_576
    } else {
        262_144
    })
}

fn zhipu(id: &str) -> Option<u32> {
    if !id.contains("glm") {
        return None;
    }
    if id.contains("glm-latest") {
        return Some(1_048_576);
    }
    let generation = generation_after(id, "glm-").or_else(|| generation_after(id, "glm"));
    if let Some(generation) = generation {
        if id.contains("4.5v") || id.contains("4-5v") {
            return Some(65_536);
        }
        if generation >= (5, 2) {
            return Some(1_048_576);
        }
        if has_vision_suffix(id) {
            return Some(131_072);
        }
        if generation >= (4, 6) {
            return Some(202_752);
        }
        if generation >= (4, 5) {
            return Some(131_072);
        }
    }
    Some(131_072)
}

fn xai(id: &str) -> Option<u32> {
    if !id.contains("grok") {
        return None;
    }
    if id.contains("grok-imagine") || id.contains("-tts") || id.contains("voice") {
        return None;
    }
    if id.contains("code-fast") || id.contains("build-") {
        return Some(256_000);
    }
    if let Some(generation) = generation_after(id, "grok-") {
        if id.contains("multi-agent") {
            let bare = since(Some(generation), 4, 20) && id.ends_with("multi-agent");
            return Some(if bare { 128_000 } else { 1_000_000 });
        }
        if generation >= (4, 20) {
            return Some(2_000_000);
        }
        if generation >= (4, 5) {
            return Some(500_000);
        }
        if generation >= (4, 3) {
            return Some(1_000_000);
        }
        if generation >= (4, 0) {
            return Some(if id.contains("fast") {
                2_000_000
            } else {
                256_000
            });
        }
        return Some(131_072);
    }
    Some(256_000)
}

fn nvidia(id: &str) -> Option<u32> {
    if id.contains("nemotron") {
        let guard = ["llama-3.1-nemotron-70b", "safety-guard", "content-safety"]
            .iter()
            .any(|name| id.contains(name));
        if guard {
            if id.contains("70b") {
                return Some(16_384);
            }
            if id.contains("8b") {
                return Some(8_192);
            }
            return Some(131_072);
        }
        if let Some(generation) = generation_after(id, "nemotron-") {
            if generation >= (4, 0) {
                return Some(1_048_576);
            }
            if generation >= (3, 5) {
                if id.contains("bolt") {
                    return Some(65_536);
                }
                return Some(if id.contains("super") {
                    1_000_000
                } else {
                    262_144
                });
            }
            if generation >= (3, 0) {
                let large = id.contains("ultra") || id.contains("super");
                return Some(if large { 1_000_000 } else { 262_144 });
            }
        }
        return Some(131_072);
    }
    if id.contains("ising") {
        return Some(131_072);
    }
    None
}

fn meta(id: &str) -> Option<u32> {
    if !id.contains("llama") {
        return None;
    }
    if id.contains("llama-4") || id.contains("llama4") {
        return Some(if id.contains("scout") {
            327_680
        } else {
            524_288
        });
    }
    if id.contains("guard-4") {
        return Some(163_840);
    }
    if id.contains("llama-3") || id.contains("llama3") {
        return Some(131_072);
    }
    if id.contains("llama-2") || id.contains("llama2") {
        return Some(4_096);
    }
    Some(131_072)
}

fn mistral(id: &str) -> Option<u32> {
    let family = [
        "mistral",
        "mixtral",
        "codestral",
        "devstral",
        "ministral",
        "pixtral",
        "voxtral",
        "magistral",
    ];
    if !family.iter().any(|name| id.contains(name)) {
        return None;
    }
    if id.contains("codestral") {
        return Some(256_000);
    }
    if id.contains("devstral") {
        return Some(if id.contains("small") {
            32_768
        } else {
            262_144
        });
    }
    if id.contains("pixtral") {
        return Some(128_000);
    }
    if id.contains("voxtral") {
        return Some(32_768);
    }
    if id.contains("magistral") {
        if id.contains("small-2506") {
            return Some(32_768);
        }
        return Some(if id.contains("small") {
            128_000
        } else {
            262_144
        });
    }
    if id.contains("ministral") {
        return Some(if id.contains("-3b") { 131_072 } else { 262_144 });
    }
    if id.contains("mixtral") {
        return Some(32_768);
    }
    if id.contains("mistral-5") {
        return Some(1_048_576);
    }
    if id.starts_with("mistral-large") {
        let version = tier_version(id, "mistral-large-");
        if id.contains("latest") || version.is_some_and(|v| v >= (4, 0)) {
            return Some(1_048_576);
        }
        if id.contains("2512") {
            return Some(262_144);
        }
        return Some(128_000);
    }
    if id.starts_with("mistral-medium") {
        let version = tier_version(id, "mistral-medium-");
        if id.contains("2505") {
            return Some(128_000);
        }
        if id.contains("latest") || id.contains("2604") || version.is_some_and(|v| v >= (3, 0)) {
            return Some(262_144);
        }
        return Some(128_000);
    }
    if id.starts_with("mistral-small") {
        let version = tier_version(id, "mistral-small-");
        if id.contains("2501") {
            return Some(32_768);
        }
        if id.contains("2603") || id.contains("latest") {
            return Some(262_144);
        }
        if let Some(version) = version {
            return Some(if version <= (3, 2) { 128_000 } else { 262_144 });
        }
        if id.contains("24b") {
            return Some(32_768);
        }
        return Some(128_000);
    }
    if id.contains("mistral-nemo") {
        return Some(131_072);
    }
    Some(32_768)
}

fn cohere(id: &str) -> Option<u32> {
    if id.starts_with("command") {
        if id.contains("command-a") {
            if id.contains("plus") {
                return Some(192_000);
            }
            if id.contains("vision") {
                return Some(128_000);
            }
            return Some(256_000);
        }
        return Some(128_000);
    }
    if id.starts_with("north-") {
        return Some(256_000);
    }
    None
}

fn microsoft(id: &str) -> Option<u32> {
    if id.starts_with("phi-4") {
        if id.contains("-mini") || id.contains("-multimodal") {
            return Some(131_072);
        }
        return Some(if id.contains("reasoning") {
            32_768
        } else {
            16_384
        });
    }
    if id.starts_with("phi-3") {
        return Some(131_072);
    }
    None
}

fn amazon(id: &str) -> Option<u32> {
    if !id.starts_with("nova-") {
        return None;
    }
    if id.contains("nova-2") {
        return Some(1_000_000);
    }
    Some(if id.contains("micro") {
        128_000
    } else {
        300_000
    })
}

fn minimax(id: &str) -> Option<u32> {
    if !id.contains("minimax") {
        return None;
    }
    if let Some((_, rest)) = id.split_once("minimax-m")
        && let Some((major, tail)) = leading_number(rest)
    {
        let minor = tail
            .strip_prefix('.')
            .and_then(|dotted| leading_number(dotted).map(|(minor, _)| minor))
            .unwrap_or(0);
        let generation = (major, minor);
        if generation >= (3, 0) {
            return Some(1_048_576);
        }
        if generation >= (2, 1) {
            return Some(204_800);
        }
        return Some(1_000_000);
    }
    Some(1_000_000)
}

fn bytedance(id: &str) -> Option<u32> {
    if !id.starts_with("seed-") {
        return None;
    }
    if let Some(generation) = generation_after(id, "seed-") {
        if generation >= (2, 2) {
            return Some(1_048_576);
        }
        if generation >= (2, 1) {
            return Some(if id.contains("turbo") {
                262_144
            } else {
                1_048_576
            });
        }
        if generation >= (2, 0) {
            return Some(262_144);
        }
        if generation >= (1, 0) {
            return Some(256_000);
        }
    }
    Some(256_000)
}

fn tencent(id: &str) -> Option<u32> {
    if id.starts_with("hy-mt") {
        return Some(8_192);
    }
    if id.starts_with("hy4") {
        return Some(1_048_576);
    }
    if id.starts_with("hy3") || id.contains("hunyuan") {
        return Some(262_144);
    }
    None
}

fn xiaomi(id: &str) -> Option<u32> {
    if !id.contains("mimo-") {
        return None;
    }
    if let Some(generation) = generation_after(id, "mimo-v") {
        if generation >= (2, 5) || id.contains("pro") {
            return Some(1_048_576);
        }
        return Some(262_144);
    }
    Some(262_144)
}

fn inclusion(id: &str) -> Option<u32> {
    let family = ["ling-", "ring-", "lingsante"];
    if !family.iter().any(|name| id.starts_with(name)) {
        return None;
    }
    Some(if id.contains("1019") {
        1_000_000
    } else {
        262_144
    })
}

/// Whether the id names a version at or above `major.minor`, e.g. `(4, 6)`
/// matches `claude-opus-4-6` and `glm-5.3`.
fn since(generation: Option<(u32, u32)>, major: u32, minor: u32) -> bool {
    generation.is_some_and(|generation| generation >= (major, minor))
}

/// The version a model id carries after `prefix` as `(major, minor)`.
fn generation_after(id: &str, prefix: &str) -> Option<(u32, u32)> {
    let rest = id.split_once(prefix).map(|(_, rest)| rest)?;
    let (major, tail) = leading_number(rest)?;
    let minor = if let Some(dotted) = tail.strip_prefix('.') {
        leading_number(dotted).map(|(minor, _)| minor).unwrap_or(0)
    } else if let Some(dashed) = tail.strip_prefix('-') {
        dash_minor(dashed).unwrap_or(0)
    } else {
        0
    };
    Some((major, minor))
}

/// A mistral tier's version, when the number after the tier name is one: a
/// release date (`2503`, `2604`) is not a version, so those read as `None`.
fn tier_version(id: &str, prefix: &str) -> Option<(u32, u32)> {
    generation_after(id, prefix).filter(|(major, _)| *major < 100)
}

/// A minor written with a dash, two digits at most and not running into a
/// letter: `4-6` yes, `14b` and the date `0709` no.
fn dash_minor(text: &str) -> Option<u32> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 || end > 2 {
        return None;
    }
    if text[end..]
        .chars()
        .next()
        .is_some_and(|next| next.is_ascii_alphanumeric())
    {
        return None;
    }
    text[..end].parse().ok()
}

/// The digits a string starts with, and the rest of it.
fn leading_number(text: &str) -> Option<(u32, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    text[..end].parse().ok().map(|value| (value, &text[end..]))
}

/// The largest parameter count an id names as `<n>b`: `qwen3-30b-a3b` is a
/// 30B model, `qwen3.5-0.8b` is a 0.8B one.
fn parameters_b(id: &str) -> Option<f32> {
    let mut best: Option<f32> = None;
    for (index, _) in id.match_indices('b') {
        if id[index + 1..]
            .chars()
            .next()
            .is_some_and(|next| next.is_ascii_alphanumeric())
        {
            continue;
        }
        let head = &id[..index];
        let start = head
            .rfind(|c: char| !c.is_ascii_digit() && c != '.')
            .map(|at| at + 1)
            .unwrap_or(0);
        if let Ok(size) = head[start..].parse::<f32>() {
            best = Some(best.map_or(size, |current| current.max(size)));
        }
    }
    best
}

/// A vision variant's letter directly after the generation: `glm-4.6v`,
/// `glm-5v-turbo`.
fn has_vision_suffix(id: &str) -> bool {
    let chars: Vec<char> = id.chars().collect();
    chars.iter().enumerate().any(|(index, c)| {
        *c == 'v'
            && index > 0
            && chars[index - 1].is_ascii_digit()
            && chars
                .get(index + 1)
                .map(|next| !next.is_ascii_alphanumeric())
                .unwrap_or(true)
    })
}

/// A capacity written into a model identifier, like `gpt-4-32k` or a
/// proxied `*-128k`. Only a bare number followed by `k`/`m` at a boundary
/// counts, so version and parameter counts (`72b`, `2.5`) do not.
fn explicit_capacity(id: &str) -> Option<u32> {
    let chars: Vec<char> = id.chars().collect();
    let mut digits = String::new();
    let mut best: Option<u32> = None;
    for (i, c) in chars.iter().enumerate() {
        if c.is_ascii_digit() {
            digits.push(*c);
            continue;
        }
        let is_unit = matches!(c, 'k' | 'm');
        let boundary = chars
            .get(i + 1)
            .map(|next| !next.is_ascii_alphanumeric())
            .unwrap_or(true);
        if is_unit
            && boundary
            && !digits.is_empty()
            && let Ok(count) = digits.parse::<u64>()
        {
            let multiplier = if *c == 'm' { 1_048_576 } else { 1024 };
            if let Ok(capacity) = u32::try_from(count.saturating_mul(multiplier))
                && capacity > 0
            {
                best = Some(best.map_or(capacity, |current| current.max(capacity)));
            }
        }
        digits.clear();
    }
    best
}

#[cfg(test)]
mod tests {
    use super::detect;

    #[test]
    fn explicit_capacity_beats_the_family_table() {
        assert_eq!(detect("gpt-4o-32k"), Some(32_768));
        assert_eq!(detect("openai/gpt-4-128k"), Some(131_072));
        assert_eq!(detect("acme/claude-sonnet-4-1m"), Some(1_048_576));
        assert_eq!(detect("nvidia/minimax/minimax-m1-80k"), Some(81_920));
        assert_eq!(detect("qwen2.5-72b"), Some(32_768));
    }

    #[test]
    fn openai_windows_follow_the_generation() {
        assert_eq!(detect("gpt-4o-mini"), Some(128_000));
        assert_eq!(detect("gpt-4.1-mini"), Some(1_047_576));
        assert_eq!(detect("gpt-4"), Some(8_192));
        assert_eq!(detect("o3-mini"), Some(200_000));
        assert_eq!(detect("gpt-5"), Some(400_000));
        assert_eq!(detect("gpt-5.4"), Some(1_050_000));
        assert_eq!(detect("gpt-5.4-mini"), Some(400_000));
        assert_eq!(detect("gpt-5.3-spark"), Some(128_000));
    }

    #[test]
    fn claude_windows_follow_the_generation() {
        assert_eq!(detect("claude-sonnet-4-20250514"), Some(200_000));
        assert_eq!(detect("claude-sonnet-4-5-20250929"), Some(200_000));
        assert_eq!(detect("claude-opus-4-6"), Some(1_000_000));
        assert_eq!(detect("claude-opus-4.6"), Some(1_000_000));
        assert_eq!(detect("claude-3-5-sonnet"), Some(200_000));
        assert_eq!(detect("claude-sonnet-4-6-latest"), Some(1_000_000));
    }

    #[test]
    fn deepseek_windows_follow_the_generation() {
        assert_eq!(detect("deepseek-chat"), Some(163_840));
        assert_eq!(detect("deepseek-reasoner"), Some(163_840));
        assert_eq!(detect("deepseek-v3.2-exp"), Some(163_840));
        assert_eq!(detect("deepseek-v3.2"), Some(163_840));
        assert_eq!(detect("deepseek-v4-flash"), Some(1_048_576));
        assert_eq!(detect("deepseek-v4.1-flash"), Some(1_048_576));
        assert_eq!(detect("deepseek-r1-distill-qwen-32b"), Some(32_768));
        assert_eq!(detect("deepseek-r1-0528"), Some(163_840));
    }

    #[test]
    fn qwen_windows_follow_the_generation() {
        assert_eq!(detect("qwen2.5-72b-instruct"), Some(32_768));
        assert_eq!(detect("qwen-2.5-72b-instruct"), Some(32_768));
        assert_eq!(detect("qwen3-14b"), Some(40_960));
        assert_eq!(detect("qwen3-max"), Some(262_144));
        assert_eq!(detect("qwen3.5-27b"), Some(262_144));
        assert_eq!(detect("qwen3.5-0.8b"), Some(32_768));
        assert_eq!(detect("qwen3.5-9b"), Some(262_144));
        assert_eq!(detect("qwen3.5-flash"), Some(1_000_000));
        assert_eq!(detect("qwen3-vl-32b"), Some(262_144));
        assert_eq!(detect("qwen4-35b-a3b"), Some(1_048_576));
        assert_eq!(detect("qwen-long"), Some(10_000_000));
        assert_eq!(detect("qwq-32b"), Some(32_768));
    }

    #[test]
    fn moonshot_and_zhipu_windows_follow_the_generation() {
        assert_eq!(detect("kimi-k2"), Some(131_072));
        assert_eq!(detect("kimi-k2-instruct"), Some(131_072));
        assert_eq!(detect("kimi-k2.5"), Some(262_144));
        assert_eq!(detect("kimi-k2-thinking"), Some(262_144));
        assert_eq!(detect("kimi-k3"), Some(1_048_576));
        assert_eq!(detect("nvidia/moonshotai/kimi-k3.1-pro"), Some(1_048_576));
        assert_eq!(detect("glm-5.3"), Some(1_048_576));
        assert_eq!(detect("nvidia/z-ai/glm-5.3-flash"), Some(1_048_576));
        assert_eq!(detect("glm-4.6"), Some(202_752));
        assert_eq!(detect("glm-4.6v-flash"), Some(131_072));
        assert_eq!(detect("glm-4.5-air"), Some(131_072));
        assert_eq!(detect("glm-4.5v"), Some(65_536));
    }

    #[test]
    fn the_rest_of_the_families_are_recognised() {
        assert_eq!(detect("gemini-2.5-pro"), Some(1_048_576));
        assert_eq!(detect("gemini-3.1-pro-preview"), Some(1_048_576));
        assert_eq!(detect("gemma-3-27b-it"), Some(131_072));
        assert_eq!(detect("gemma-4-31b-it"), Some(262_144));
        assert_eq!(detect("gemma-4-12b-it"), Some(32_768));
        assert_eq!(detect("grok-4"), Some(256_000));
        assert_eq!(detect("grok-4.3"), Some(1_000_000));
        assert_eq!(detect("grok-4.7"), Some(500_000));
        assert_eq!(detect("llama-3.3-70b-instruct"), Some(131_072));
        assert_eq!(detect("llama-4-scout"), Some(327_680));
        assert_eq!(detect("meta/llama-4-maverick"), Some(524_288));
        assert_eq!(detect("nvidia/nemotron-3-super"), Some(1_000_000));
        assert_eq!(detect("mistral-large-4"), Some(1_048_576));
        assert_eq!(detect("mistral-medium-3"), Some(262_144));
        assert_eq!(detect("mistral-small-3.2-24b"), Some(128_000));
        assert_eq!(detect("phi-4"), Some(16_384));
        assert_eq!(detect("command-a"), Some(256_000));
        assert_eq!(detect("minimax-m3"), Some(1_048_576));
        assert_eq!(detect("seed-2.1-turbo"), Some(262_144));
        assert_eq!(detect("mimo-v2.5-pro"), Some(1_048_576));
        assert_eq!(detect("unknown-local-model"), None);
    }

    #[test]
    fn an_explicit_value_zero_is_not_a_capacity() {
        assert_eq!(detect("model-0k"), None);
        assert_eq!(detect(""), None);
    }
}
