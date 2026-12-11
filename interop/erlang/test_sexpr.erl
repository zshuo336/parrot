-module(test_sexpr).
-export([run/0]).

run() ->
    test_golden_vectors(),
    test_rationals_and_helpers(),
    test_security_limits(),
    io:format("parrot_sexpr: all tests passed~n"),
    halt(0).

test_golden_vectors() ->
    {ok, Raw} = file:read_file("../golden-vectors.sexp"),
    {ok, Parsed} = parrot_sexpr:decode(Raw),
    Map = parrot_sexpr:to_map(Parsed),
    <<"parrot-sexpr-1.0">> = maps:get(<<"spec">>, Map),

    Scalars = maps:get(<<"scalars">>, Map),
    true = maps:get(<<"bool-t">>, Scalars),
    false = maps:get(<<"bool-f">>, Scalars),
    42 = maps:get(<<"int-pos">>, Scalars),
    -1024 = maps:get(<<"int-neg">>, Scalars),
    FloatVal = maps:get(<<"float-val">>, Scalars),
    true = abs(FloatVal - 3.14159) < 1.0e-6,
    <<"line1\nline2\t\"quoted\"\\slash">> = maps:get(<<"str-esc">>, Scalars),
    <<"risk-check">> = maps:get(<<"sym-val">>, Scalars),
    undefined = maps:get(<<"null-val">>, Scalars),

    Cols = maps:get(<<"collections">>, Map),
    [1, 2, 3] = maps:get(<<"list-val">>, Cols),
    [] = maps:get(<<"empty-list">>, Cols),
    [10, 20, 30] = maps:get(<<"vec-val">>, Cols),
    {bytes, <<0, 127, 255>>} = maps:get(<<"bytes-val">>, Cols),

    Fsm = maps:get(<<"fsm-fire">>, Map),
    <<"PAY">> = maps:get(<<"event">>, Fsm),
    199 = maps:get(<<"amount">>, maps:get(<<"payload">>, Fsm)),

    Eval = maps:get(<<"eval-run">>, Map),
    <<"L1-COMPUTE">> = maps:get(<<"profile">>, Eval),

    %% Round-trip encode -> decode -> to_map
    Encoded = parrot_sexpr:encode(Parsed),
    {ok, Reparsed} = parrot_sexpr:decode(Encoded),
    Map = parrot_sexpr:to_map(Reparsed),
    ok.

test_rationals_and_helpers() ->
    true = parrot_sexpr:is_datum_type_key(<<"bin:merak.eval.Run#v1+datum">>),
    false = parrot_sexpr:is_datum_type_key(<<"bin:merak.eval.Run#v1">>),
    <<"bin:merak.eval.Run#v1">> = parrot_sexpr:strip_datum_suffix(<<"bin:merak.eval.Run#v1+datum">>),

    {ok, RatVal} = parrot_sexpr:decode(<<"((price . 1/10) (delta . -3/4))">>),
    RatMap = parrot_sexpr:to_map(RatVal),
    {rational, 1, 10} = maps:get(<<"price">>, RatMap),
    {rational, -3, 4} = maps:get(<<"delta">>, RatMap),

    Enc = parrot_sexpr:encode(#{<<"price">> => {rational, 1, 10}, <<"ok">> => true}),
    {ok, Dec} = parrot_sexpr:decode(Enc),
    #{<<"price">> := {rational, 1, 10}, <<"ok">> := true} = parrot_sexpr:to_map(Dec),
    ok.

test_security_limits() ->
    {error, datum_labels_forbidden} = parrot_sexpr:decode(<<"#0=(1 . #0#)">>),
    Deep = iolist_to_binary([lists:duplicate(70, $( ), <<"1">>, lists:duplicate(70, $) )]),
    {error, max_depth_exceeded} = parrot_sexpr:decode(Deep),
    {error, payload_too_large} = parrot_sexpr:decode(<<"1234567890">>, 64, 4),
    {error, byte_out_of_range} = parrot_sexpr:decode(<<"#vu8(256)">>),
    {error, trailing_tokens} = parrot_sexpr:decode(<<"(1 2) extra">>),
    {error, unterminated_block_comment} = parrot_sexpr:decode(<<"#| nope">>),
    {error, unterminated_string} = parrot_sexpr:decode(<<"\"nope">>),
    ok.
