#[test]
fn parse_refuse_option_list_keeps_tokens_verbatim() {
    // upstream: options.c:1079-1093 - space is the only separator, and tokens
    // keep their case and their repeats.
    let options = parse_refuse_option_list("delete, ICONV ,compress delete");
    assert_eq!(options, ["delete,", "ICONV", ",compress", "delete"]);
    assert!(parse_refuse_option_list("   ").is_empty());
}
