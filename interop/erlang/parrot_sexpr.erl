%%% Zero-dependency Parrot S-Expr 1.0 (L0 DATA_ONLY) codec for Wire 1.0 `+datum`.
%%% Strict pure-data parsing and canonical rendering (depth <= 64, <= 1 MiB,
%%% no eval, no cyclic `#0=` datum labels).
-module(parrot_sexpr).

-export([
    decode/1,
    decode/3,
    encode/1,
    to_map/1,
    is_datum_type_key/1,
    strip_datum_suffix/1
]).

-define(MAX_DEPTH, 64).
-define(MAX_PAYLOAD_BYTES, 1048548).

is_datum_type_key(Bin) when is_binary(Bin) ->
    Size = byte_size(Bin),
    Size >= 6 andalso binary:part(Bin, Size - 6, 6) =:= <<"+datum">>.

strip_datum_suffix(Bin) when is_binary(Bin) ->
    case is_datum_type_key(Bin) of
        true -> binary:part(Bin, 0, byte_size(Bin) - 6);
        false -> Bin
    end.

decode(Input) when is_list(Input) ->
    decode(unicode:characters_to_binary(Input), ?MAX_DEPTH, ?MAX_PAYLOAD_BYTES);
decode(Input) when is_binary(Input) ->
    decode(Input, ?MAX_DEPTH, ?MAX_PAYLOAD_BYTES).

decode(Input, MaxDepth, MaxBytes) when is_binary(Input) ->
    case byte_size(Input) > MaxBytes of
        true -> {error, payload_too_large};
        false ->
            try
                {Val, Rest0} = parse_datum(Input, 0, MaxDepth),
                Rest1 = skip_ws(Rest0),
                case Rest1 of
                    <<>> -> {ok, Val};
                    _ -> {error, trailing_tokens}
                end
            catch
                throw:{sexpr_error, Reason} -> {error, Reason}
            end
    end.

skip_ws(<<C, Rest/binary>>) when C =:= $\s; C =:= $\t; C =:= $\n; C =:= $\r ->
    skip_ws(Rest);
skip_ws(<<$;, Rest/binary>>) ->
    skip_ws(skip_line(Rest));
skip_ws(<<"#|", Rest/binary>>) ->
    skip_ws(skip_block_comment(Rest, 1));
skip_ws(Bin) ->
    Bin.

skip_line(<<$\n, Rest/binary>>) -> Rest;
skip_line(<<_, Rest/binary>>) -> skip_line(Rest);
skip_line(<<>>) -> <<>>.

skip_block_comment(Rest, 0) -> Rest;
skip_block_comment(<<"#|", Rest/binary>>, Depth) ->
    skip_block_comment(Rest, Depth + 1);
skip_block_comment(<<"|#", Rest/binary>>, Depth) ->
    skip_block_comment(Rest, Depth - 1);
skip_block_comment(<<_, Rest/binary>>, Depth) ->
    skip_block_comment(Rest, Depth);
skip_block_comment(<<>>, _Depth) ->
    throw({sexpr_error, unterminated_block_comment}).

parse_datum(_Bin, Depth, MaxDepth) when Depth > MaxDepth ->
    throw({sexpr_error, max_depth_exceeded});
parse_datum(Bin0, Depth, MaxDepth) ->
    Bin = skip_ws(Bin0),
    case Bin of
        <<>> -> throw({sexpr_error, unexpected_eof});
        <<$(, Rest/binary>> -> parse_list(Rest, $), Depth + 1, MaxDepth, []);
        <<$[, Rest/binary>> -> parse_list(Rest, $], Depth + 1, MaxDepth, []);
        <<$", Rest/binary>> -> parse_string(Rest, []);
        <<$#, Rest/binary>> -> parse_hash(Rest, Depth, MaxDepth);
        <<$), _/binary>> -> throw({sexpr_error, unexpected_closing_paren});
        <<$], _/binary>> -> throw({sexpr_error, unexpected_closing_bracket});
        _ -> parse_atom(Bin)
    end.

parse_list(Bin0, Closer, Depth, MaxDepth, Acc) ->
    Bin = skip_ws(Bin0),
    case Bin of
        <<>> -> throw({sexpr_error, unterminated_list});
        <<C, Rest/binary>> when C =:= Closer ->
            {lists:reverse(Acc), Rest};
        <<$., Rest/binary>> ->
            case is_dot_delim(Rest) of
                true ->
                    case Acc of
                        [] -> throw({sexpr_error, unexpected_dot});
                        _ ->
                            {Tail, Rest1} = parse_datum(Rest, Depth, MaxDepth),
                            Rest2 = skip_ws(Rest1),
                            case Rest2 of
                                <<C2, Rest3/binary>> when C2 =:= Closer ->
                                    {fold_dotted(Acc, Tail), Rest3};
                                _ ->
                                    throw({sexpr_error, expected_closer_after_dot})
                            end
                    end;
                false ->
                    {Elem, Rest1} = parse_datum(Bin, Depth, MaxDepth),
                    parse_list(Rest1, Closer, Depth, MaxDepth, [Elem | Acc])
            end;
        _ ->
            {Elem, Rest1} = parse_datum(Bin, Depth, MaxDepth),
            parse_list(Rest1, Closer, Depth, MaxDepth, [Elem | Acc])
    end.

is_dot_delim(<<>>) -> true;
is_dot_delim(<<C, _/binary>>)
  when C =:= $\s; C =:= $\t; C =:= $\n; C =:= $\r;
       C =:= $(; C =:= $); C =:= $[; C =:= $]; C =:= $"; C =:= $; -> true;
is_dot_delim(_) -> false.

fold_dotted([Single], Tail) -> {pair, Single, Tail};
fold_dotted([H | T], Tail) -> fold_dotted(T, {pair, H, Tail}).

parse_string(<<$", Rest/binary>>, Acc) ->
    {iolist_to_binary(lists:reverse(Acc)), Rest};
parse_string(<<$\\, Esc, Rest/binary>>, Acc) ->
    Char = case Esc of
        $n -> $\n;
        $r -> $\r;
        $t -> $\t;
        $" -> $";
        $\\ -> $\\;
        _ -> throw({sexpr_error, {bad_escape, Esc}})
    end,
    parse_string(Rest, [Char | Acc]);
parse_string(<<C, Rest/binary>>, Acc) ->
    parse_string(Rest, [C | Acc]);
parse_string(<<>>, _Acc) ->
    throw({sexpr_error, unterminated_string}).

parse_hash(<<C, _/binary>>, _Depth, _MaxDepth) when C >= $0, C =< $9 ->
    throw({sexpr_error, datum_labels_forbidden});
parse_hash(<<"vu8(", Rest/binary>>, Depth, MaxDepth) ->
    parse_bytevector(Rest, Depth + 1, MaxDepth, []);
parse_hash(<<$(, Rest/binary>>, Depth, MaxDepth) ->
    {Elems, Rest1} = parse_list(Rest, $), Depth + 1, MaxDepth, []),
    case is_list(Elems) of
        true -> {{vec, Elems}, Rest1};
        false -> throw({sexpr_error, dotted_vector})
    end;
parse_hash(Bin, _Depth, _MaxDepth) ->
    {Tok, Rest} = take_atom(Bin, []),
    case string:lowercase(Tok) of
        <<"t">> -> {true, Rest};
        <<"true">> -> {true, Rest};
        <<"f">> -> {false, Rest};
        <<"false">> -> {false, Rest};
        _ -> throw({sexpr_error, {unsupported_hash, Tok}})
    end.

parse_bytevector(Bin0, Depth, MaxDepth, Acc) ->
    Bin = skip_ws(Bin0),
    case Bin of
        <<>> -> throw({sexpr_error, unterminated_bytevector});
        <<$), Rest/binary>> -> {{bytes, list_to_binary(lists:reverse(Acc))}, Rest};
        _ ->
            {Elem, Rest1} = parse_datum(Bin, Depth, MaxDepth),
            case is_integer(Elem) andalso Elem >= 0 andalso Elem =< 255 of
                true -> parse_bytevector(Rest1, Depth, MaxDepth, [Elem | Acc]);
                false -> throw({sexpr_error, byte_out_of_range})
            end
    end.

parse_atom(Bin) ->
    {Tok, Rest} = take_atom(Bin, []),
    {classify_atom(Tok), Rest}.

take_atom(<<>>, Acc) ->
    {list_to_binary(lists:reverse(Acc)), <<>>};
take_atom(<<C, _/binary>> = Bin, Acc)
  when C =:= $\s; C =:= $\t; C =:= $\n; C =:= $\r;
       C =:= $(; C =:= $); C =:= $[; C =:= $]; C =:= $"; C =:= $; ->
    {list_to_binary(lists:reverse(Acc)), Bin};
take_atom(<<C, Rest/binary>>, Acc) ->
    take_atom(Rest, [C | Acc]).

classify_atom(Tok) ->
    Str = binary_to_list(Tok),
    case string:split(Str, "/", all) of
        [NumS, DenS] ->
            case {parse_int(NumS), parse_int(DenS)} of
                {{ok, N}, {ok, D}} when D > 0 -> {rational, N, D};
                {{ok, _}, {ok, D}} when D =< 0 -> throw({sexpr_error, invalid_rational});
                _ -> {sym, Tok}
            end;
        _ ->
            case parse_int(Str) of
                {ok, I} -> I;
                error ->
                    case parse_float(Str) of
                        {ok, F} -> F;
                        error -> {sym, Tok}
                    end
            end
    end.

parse_int(Str) ->
    case string:to_integer(Str) of
        {Int, []} -> {ok, Int};
        _ -> error
    end.

parse_float(Str) ->
    case string:to_float(Str) of
        {F, []} -> {ok, F};
        _ -> error
    end.

to_map(List) when is_list(List) ->
    case is_alist(List) of
        true ->
            lists:foldl(
                fun({pair, K, V}, Acc) ->
                    Key = case K of {sym, S} -> S; B when is_binary(B) -> B end,
                    Acc#{Key => to_native(V)}
                end,
                #{},
                List);
        false ->
            [to_native(X) || X <- List]
    end;
to_map(Other) ->
    to_native(Other).

to_native({sym, <<"null">>}) -> undefined;
to_native({sym, S}) -> S;
to_native({vec, Elems}) -> [to_native(X) || X <- Elems];
to_native({bytes, B}) -> {bytes, B};
to_native({rational, N, D}) -> {rational, N, D};
to_native({pair, A, B}) -> {to_native(A), to_native(B)};
to_native(List) when is_list(List) -> to_map(List);
to_native(Other) -> Other.

is_alist([]) -> false;
is_alist(List) ->
    lists:all(
        fun({pair, {sym, _}, _}) -> true;
           ({pair, B, _}) when is_binary(B) -> true;
           (_) -> false
        end,
        List).

encode(Val) ->
    iolist_to_binary(encode_io(Val, 0)).

encode_io(_Val, Depth) when Depth > ?MAX_DEPTH ->
    error(max_depth_exceeded);
encode_io(true, _) -> <<"#t">>;
encode_io(false, _) -> <<"#f">>;
encode_io(undefined, _) -> <<"null">>;
encode_io(I, _) when is_integer(I) -> integer_to_binary(I);
encode_io(F, _) when is_float(F) -> float_to_binary(F, [short]);
encode_io({rational, N, D}, _) ->
    [integer_to_binary(N), <<"/">>, integer_to_binary(D)];
encode_io({sym, S}, _) when is_binary(S) -> S;
encode_io({bytes, B}, _) when is_binary(B) ->
    Parts = [integer_to_binary(X) || <<X>> <= B],
    [<<"#vu8(">>, lists:join(<<" ">>, Parts), <<")">>];
encode_io({vec, Elems}, Depth) ->
    Parts = [encode_io(E, Depth + 1) || E <- Elems],
    [<<"#(">>, lists:join(<<" ">>, Parts), <<")">>];
encode_io({pair, A, B}, Depth) ->
    [<<"(">>, encode_io(A, Depth + 1), <<" . ">>, encode_io(B, Depth + 1), <<")">>];
encode_io(Bin, _) when is_binary(Bin) ->
    [<<"\"">>, escape_str(Bin), <<"\"">>];
encode_io(Map, Depth) when is_map(Map) ->
    Entries = [
        [<<"(">>, encode_key(K), <<" . ">>, encode_io(V, Depth + 1), <<")">>]
        || {K, V} <- lists:sort(maps:to_list(Map))
    ],
    [<<"(">>, lists:join(<<" ">>, Entries), <<")">>];
encode_io(List, Depth) when is_list(List) ->
    Parts = [encode_io(E, Depth + 1) || E <- List],
    [<<"(">>, lists:join(<<" ">>, Parts), <<")">>].

encode_key(K) when is_binary(K) -> K;
encode_key(K) when is_atom(K) -> atom_to_binary(K, utf8).

escape_str(Bin) ->
    << <<(case C of
              $\\ -> <<"\\\\">>;
              $" -> <<"\\\"">>;
              $\n -> <<"\\n">>;
              $\r -> <<"\\r">>;
              $\t -> <<"\\t">>;
              _ -> <<C>>
          end)/binary>> || <<C>> <= Bin >>.
