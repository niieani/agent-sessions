//! Native response templates: loops, conditions, state and computed values.
use agent_sessions::chatgpt::presentation::{Presentation, interpret};
use serde_json::{Value, json};

fn native(text: &str, bindings: Value) -> Value {
    json!({"id":"answer","author":{"role":"assistant"},"content":{"parts":[text]},
        "metadata":{"model_dil_v2":{"code":"neverExecute()","appData":{"opGenui":{"modelDataBindings":bindings}}}}})
}
fn shown(text: &str) -> Presentation {
    interpret(&native(text, json!({})), "conversation").unwrap()
}
/// Nonblank lines, for templates whose vertical spacing is incidental.
fn lines(shown: &Presentation) -> Vec<&str> {
    shown
        .text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect()
}
fn resolved(expression: &str) -> String {
    let shown = shown(&format!("[{{{expression}}}]"));
    assert!(shown.issues.is_empty(), "{expression}: {}", shown.text);
    shown.text[1..shown.text.len() - 1].to_owned()
}

/// The shape of a native interactive checklist, with invented content.
const CHECKLIST: &str = include_str!("../fixtures/chatgpt-templates/checklist.txt");

#[test]
fn interactive_checklist_keeps_every_item_with_its_details() {
    let shown = shown(CHECKLIST);
    let expected = include_str!("../fixtures/chatgpt-templates/checklist.md");
    assert_eq!(shown.text.trim(), expected.trim(), "{}", shown.text);
    assert!(shown.issues.is_empty(), "{:?}", shown.issues);
    assert!(shown.references.is_empty());
}

#[test]
fn loops_expand_nested_data_and_table_rows() {
    let shown = shown(
        r#"{@body const shelves=[{name:"Low",height:150},{name:"High",height:110}]}
<table>
  <table-row><table-cell>**Shelf**</table-cell><table-cell>**119 mm**</table-cell><table-cell>**139 mm**</table-cell></table-row>
  {#each shelves as shelf}
    <table-row key={shelf.name}>
      <table-cell>{shelf.name}</table-cell>
      {#each [119,139] as opening}
        <table-cell>
          <text color={opening>shelf.height?"success":"danger"}>{opening-shelf.height>0?"+":""}{opening-shelf.height} mm</text>
        </table-cell>
      {/each}
    </table-row>
  {/each}
</table>

After."#,
    );
    assert!(
        shown.text.contains(
            "| **Shelf** | **119 mm** | **139 mm** |\n|---|---|---|\n| Low | -31 mm | -11 mm |\n| High | +9 mm | +29 mm |\n"
        ),
        "{}",
        shown.text
    );
    assert!(shown.text.ends_with("After."));
    assert!(shown.issues.is_empty(), "{:?}", shown.issues);
}

#[test]
fn markdown_rows_inside_loops_stay_one_table() {
    let shown = shown(
        "| Name | Size |\n|---|---|\n{#each [{n:\"A|B\",s:1},{n:\"C\",s:2}] as r}\n| {r.n} | {r.s} |\n{/each}\n\nDone.",
    );
    assert_eq!(
        shown.text,
        "| Name | Size |\n|---|---|\n| A\\|B | 1 |\n| C | 2 |\n\nDone."
    );
}

#[test]
fn conditions_follow_data_but_reveal_everything_a_reader_could_toggle() {
    let shown = shown(
        r#"{@body const [mode,setMode] = DIL.useState("brief")}
{@body const [open,setOpen] = DIL.useState(false)}
{#each [1,2,3] as n}
  <text>{#if n===1}one{:else if n===2}two{:else}many{/if}</text>
{:else}
  <text>nothing</text>
{/each}
{#each [] as n}<text>{n}</text>{:else}<text>empty list</text>{/each}
{#if open}
  <text>Collapsed detail.</text>
{/if}
{#if mode==="brief"}<text>Brief view.</text>{:else}<text>Full view.</text>{/if}"#,
    );
    assert_eq!(
        lines(&shown),
        [
            "one",
            "two",
            "many",
            "empty list",
            "Collapsed detail.",
            "Brief view.",
            "Full view."
        ]
    );
    assert!(shown.issues.is_empty());
}

#[test]
fn controls_show_their_captured_state_and_destinations() {
    let shown = shown(
        r#"{@body const [size,setSize] = DIL.useState("m")}
{@body const [count,setCount] = DIL.useState(7)}
{@body const [open,setOpen] = DIL.useState(true)}
<segmented-control value={size} onChange={setSize} options={[{"label":"Small","value":"s"},{"label":"Medium","value":"m"}]}/>
<slider min={1} max={15} value={count} onChange={setCount}/>
<label>Notes</label>
<input value={""} onChange={v=>save(`${v}`)} placeholder="e.g. blue"/>
<checkbox checked={count>5}>Enough</checkbox>
<button onClick={()=>setOpen(!open)}>{open?"Hide":"Show"}</button>
<button onClick={()=>GenUI.openUrl("https://example.com/find?q="+encodeURIComponent("two words"))}><icon name="play"/> Listen</button>
<button onClick={()=>GenUI.issueNewTurn(`Compare ${size}`)}>Compare sizes</button>"#,
    );
    let lines = lines(&shown);
    assert_eq!(
        lines[..6],
        [
            "- Small",
            "- Medium (selected)",
            "Slider: 7 (from 1 to 15)",
            "Notes",
            "Input (empty): e.g. blue",
            "- [x] Enough"
        ],
        "{}",
        shown.text
    );
    assert!(lines[6].starts_with("[Listen]("), "{}", shown.text);
    assert!(lines[6].ends_with("Button: Compare sizes") || lines[7] == "Button: Compare sizes");
    assert!(!shown.text.contains("Hide"));
    assert!(
        shown.references.iter().any(|r| {
            format!("{:?}", r.target).contains("https://example.com/find?q=two%20words")
        })
    );
}

#[test]
fn numbered_lists_continue_across_inline_code() {
    let shown = shown(
        "<list marker=\"number\">\n  <list-item>Set `mode`.</list-item>\n  <list-item>Restart.</list-item>\n</list>\nEnd.",
    );
    assert_eq!(
        lines(&shown),
        ["1. Set `mode`.", "2. Restart.", "End."],
        "{}",
        shown.text
    );
}

#[test]
fn expressions_follow_javascript_semantics() {
    for (expression, expected) in [
        ("1+2*3**2", "19"),
        ("(2.5).toFixed(0)", "3"),
        ("(1.45).toFixed(1)", "1.4"),
        ("(9.995).toFixed(1)", "10.0"),
        ("(-0.04).toFixed(1)", "0.0"),
        ("Math.round(-2.5)", "-2"),
        ("(1234567.891).toLocaleString(\"en-US\")", "1,234,567.891"),
        (
            "1234.5.toLocaleString(undefined,{minimumFractionDigits:2})",
            "1,234.50",
        ),
        ("0.1+0.2", "0.30000000000000004"),
        ("\"7\"*2+\"px\"", "14px"),
        ("[3,1,2].sort((a,b)=>a-b).join(\" < \")", "1 &lt; 2 &lt; 3"),
        ("Object.values({a:1,b:0}).filter(Boolean).length", "1"),
        ("[[\"x\",2],[\"y\",3]].reduce((sum,[,n])=>sum+n,0)", "5"),
        (
            "Array.from({length:3},(_,i)=>i+1).map(n=>`${n}${n>1?\"s\":\"\"}`).join()",
            "1,2s,3s",
        ),
        ("({a:{b:null}}).a?.b?.c ?? \"none\"", "none"),
        ("\"caf\\u00e9 \\ud83d\\ude00\"", "café 😀"),
        ("[1,2].every(Number.isFinite) && \"ok\"", "ok"),
        ("\" \"", " "),
        ("false", ""),
        ("undefined", ""),
        ("/* note */", ""),
    ] {
        assert_eq!(resolved(expression), expected, "{expression}");
    }
}

#[test]
fn computed_values_can_use_captured_native_bindings() {
    let native = native(
        "{#each [{ref:\"turn1item0\",n:3}] as row}\n<text><Entity ref={row.ref}/>: {turn1item0.count*row.n}</text>\n{/each}",
        json!({"turn1item0":{"title":"Widget","count":4}}),
    );
    let shown = interpret(&native, "conversation").unwrap();
    assert!(shown.text.contains("[Widget]("), "{}", shown.text);
    assert!(shown.text.trim().ends_with(": 12"), "{}", shown.text);
    assert!(shown.issues.is_empty());
}

#[test]
fn values_are_text_never_markup() {
    let shown = shown(
        r#"{#each ["<button>x</button>","{secret.value}","a `tick` *b* [c](d)","snake_case &amp; _edge_"] as v}
<text>{v}</text>
{/each}
Under <escape><</escape>2%."#,
    );
    assert_eq!(
        lines(&shown),
        [
            "&lt;button>x&lt;/button>",
            "&#123;secret.value&#125;",
            r"a \`tick\` \*b\* \[c\](d)",
            r"snake_case &amp;amp; \_edge\_",
            "Under &lt;2%."
        ]
    );
    assert!(shown.issues.is_empty());
}

#[test]
fn values_never_open_markdown_blocks() {
    for (value, expected) in [
        ("# Heading", r"\# Heading"),
        ("#1 choice", "#1 choice"),
        (" > quoted", r" \> quoted"),
        ("- item", r"\- item"),
        ("-31 mm", "-31 mm"),
        ("+", "+"),
        ("12. twelfth", r"12\. twelfth"),
        ("1.5 kg", "1.5 kg"),
        ("Title\\n---\\n2) two", "Title\n\\---\n2\\) two"),
        ("Title\\n===", "Title\n\\==="),
        ("a\\n      indented", "a\n indented"),
    ] {
        let shown = shown(&format!("{{\"{value}\"}}"));
        assert_eq!(shown.text, expected, "{value}");
    }
}

#[test]
fn unsupported_or_impure_expressions_stay_explicit_gaps() {
    let shown = shown(
        "Now {Date.now()}. Random {Math.random()}. Field {missing.field}. Zero {0/0}. {`${fetch(\"x\")}`}\n\n{#each load() as row}\nRow {row.name}\n{/each}\n\n{#if check()}\nMaybe.\n{/if}\n\nEnd.",
    );
    for expected in [
        "Now [Expression unavailable](",
        "Field [Field unavailable](",
        "[List unavailable](",
        "[Condition unavailable](",
        "Maybe.",
        "End.",
    ] {
        assert!(shown.text.contains(expected), "{expected}: {}", shown.text);
    }
    for leaked in ["{", "fetch", "load", "check()", "NaN"] {
        assert!(!shown.text.contains(leaked), "{leaked}: {}", shown.text);
    }
    assert_eq!(shown.issues.len(), 8, "{:?}", shown.issues);
}

#[test]
fn runaway_templates_stop_at_their_budget() {
    let list = "Array.from({length:10000},(_,i)=>i)";
    let shown = shown(&format!(
        "Before.\n\n{{{list}.map(a=>{list}.map(b=>a*b).length).length}}\n\n{{Array.from({{length:1e9}}).length}}\n\n{{\"x\".repeat(1e9)}}\n\n{{{list}.reduce(a=>[[[a]]],0)}}\n\n{{{}1{}}}\n\nAfter.",
        "(".repeat(5_000),
        ")".repeat(5_000)
    ));
    assert!(shown.text.starts_with("Before."));
    assert!(shown.text.ends_with("After."));
    assert_eq!(shown.text.matches("Expression unavailable").count(), 5);
    let chain = |terms: usize| self::shown(&format!("{{{}}}", vec!["1"; terms].join("+")));
    assert_eq!(chain(500).text, "500");
    let calls: String = (1..60)
        .map(|n| {
            format!(
                "const f{n}=x=>[[[[f{}(x)]]]].flat().flat().flat()[0]\n",
                n - 1
            )
        })
        .collect();
    let deep = self::shown(&format!(
        "{{@body const f0=x=>x\n{calls}}}\n{{f3(7)}} {{f59(7)}}"
    ));
    assert!(
        deep.text.starts_with("7 [Expression unavailable]("),
        "{}",
        deep.text
    );
    assert!(chain(200_000).text.contains("Expression unavailable"));
}

#[test]
fn unbalanced_templates_fall_back_without_losing_prose() {
    let shown = shown("Before.\n\n{#each [1] as n}\n<text>Inside.</text>\n\nAfter.");
    for expected in ["Before.", "[List unavailable](", "Inside.", "After."] {
        assert!(shown.text.contains(expected), "{expected}: {}", shown.text);
    }
}

#[test]
fn code_and_math_keep_their_braces() {
    let text = "Inline `{a.b}` and `{#each x as y}`.\n\n```js\n{#each [1] as n}{n}{/each}\n```\n\n    {[1,2].length} indented\n    {2 + 2}\n\n    {\"last\"}\n\n\\[\n\\frac{d^{2}}{r_{1}}\n\\]\n\nAnd \\(x_{i}\\).";
    assert_eq!(shown(text).text, text);
    let block = shown(
        "<text>Example:</text>\n\n<CodeBlock language=\"swift\">\nguard ready else { return }\n</CodeBlock>\n\n<text>After.</text>",
    );
    assert_eq!(
        block.text.trim(),
        "Example:\n\n```swift\nguard ready else { return }\n```\n\nAfter."
    );
    assert!(block.issues.is_empty());
}

#[test]
fn indented_text_after_a_closing_tag_is_not_code() {
    let shown = shown(
        "<box>\n    <title>Desk</title>\n\n    - Steel\n    - Oak\n\n    Stands alone. <Entity value={\"Nice\"}/>\n</box>",
    );
    assert_eq!(lines(&shown)[..3], ["Desk", "- Steel", "- Oak"]);
    assert!(lines(&shown)[3].starts_with("Stands alone. [Nice]("));
}
