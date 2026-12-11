%% SPDX-License-Identifier: AGPL-3.0-only
-module(parrot_tls_crl).
-behaviour(ssl_crl_cache_api).
-include_lib("public_key/include/public_key.hrl").
-export([trust/3, successor/2, lookup/3, select/2, fresh_crl/2]).

trust(Pem, Chain, Require) ->
    Entries = pem_entries(string:trim(Pem), [], 0),
    Roots = [Der || {'Certificate', Der, not_encrypted} <- Entries],
    Lists = [Der || {'CertificateList', Der, not_encrypted} <- Entries],
    true = Roots =/= [] andalso (not Require orelse Lists =/= []),
    case Lists of
        [] ->
            true = lists:any(fun(Root) -> valid_local_path(Root, Chain, #{}) end, Roots),
            {Roots, [], #{}};
        _ ->
            Issuers = [public_key:pkix_decode_cert(C, otp) || C <- Roots ++ tl(Chain)],
            CRLs = lists:foldl(fun(Der, Acc) -> add_crl(Der, Issuers, Acc) end, #{}, Lists),
            true = lists:any(fun(Root) -> valid_local_path(Root, Chain, CRLs) end, Roots),
            {Roots, [{crl_check, true}, {crl_cache, {?MODULE, {CRLs, []}}}],
             maps:map(fun(_, Der) -> version(Der) end, CRLs)}
    end.

version(Der) ->
    {'CertificateList', Tbs, _, _} = public_key:der_decode('CertificateList', Der),
    Number = case extension(?'id-ce-cRLNumber', extensions(Tbs#'TBSCertList'.crlExtensions)) of
        undefined -> undefined;
        Encoded ->
            N = public_key:der_decode('CRLNumber', Encoded),
            true = is_integer(N) andalso N >= 0, N
    end,
    {seconds(Tbs#'TBSCertList'.thisUpdate), Number, crypto:hash(sha256, Der)}.

successor(Previous, Next) ->
    maps:fold(fun(Name, Old, ok) ->
        case maps:find(Name, Next) of
            {ok, Old} -> ok;
            {ok, New} -> true = advances(Old, New), ok;
            error -> erlang:error(missing_previous_crl)
        end
    end, ok, Previous).

advances({Time, undefined, _}, {Next, _, _}) -> Next > Time;
advances({Time, Number, _}, {Next, NewNumber, _}) ->
    is_integer(NewNumber) andalso NewNumber > Number andalso Next >= Time.

%% pem_decode ignores unrecognized text. A partial last CRL must never turn
%% a trust bundle into a valid certificates-only configuration.
pem_entries(<<>>, Acc, _) -> lists:reverse(Acc);
pem_entries(Pem, Acc, Count) when Count < 128 ->
    Pattern = <<"\\A-----BEGIN (CERTIFICATE|X509 CRL)-----\\s+[A-Za-z0-9+/=\\s]+?-----END \\1-----">>,
    case re:run(Pem, Pattern, [{capture, first, index}]) of
        {match, [{0, Length}]} ->
            <<Block:Length/binary, Rest/binary>> = Pem,
            [Entry] = public_key:pem_decode(Block),
            pem_entries(string:trim(Rest), [Entry|Acc], Count+1);
        _ -> erlang:error(invalid_trust_pem)
    end;
pem_entries(_, _, _) -> erlang:error(too_many_trust_entries).

add_crl(Der, Issuers, Acc) ->
    %% OTP 27 and 29 name the first ASN.1 field differently.
    {'CertificateList', Tbs, _, _} = CRL = public_key:der_decode('CertificateList', Der),
    Name = public_key:pkix_normalize_name(public_key:pkix_crl_issuer(CRL)),
    false = maps:is_key(Name, Acc),
    Now = calendar:datetime_to_gregorian_seconds(calendar:universal_time()),
    true = seconds(Tbs#'TBSCertList'.thisUpdate) =< Now andalso Now < seconds(Tbs#'TBSCertList'.nextUpdate),
    Exts = extensions(Tbs#'TBSCertList'.crlExtensions),
    true = lists:all(fun(#'Extension'{critical=C,extnID=OID}) ->
        C =/= true andalso OID =/= ?'id-ce-issuingDistributionPoint' andalso
            OID =/= ?'id-ce-deltaCRLIndicator'
    end, Exts),
    true = lists:any(fun(#'OTPCertificate'{tbsCertificate=T}=Cert) ->
        Ext = extensions(T#'OTPTBSCertificate'.extensions),
        Usage = extension(?'id-ce-keyUsage', Ext),
        public_key:pkix_normalize_name(T#'OTPTBSCertificate'.subject) =:= Name andalso
            is_ca(extension(?'id-ce-basicConstraints', Ext)) andalso
            (Usage =:= undefined orelse lists:member(cRLSign, Usage)) andalso
            public_key:pkix_crl_verify(CRL, Cert)
    end, Issuers),
    Acc#{Name => Der}.

extensions(asn1_NOVALUE) -> [];
extensions(List) -> List.

extension(Id, List) ->
    case lists:keyfind(Id, #'Extension'.extnID, List) of
        false -> undefined;
        #'Extension'{extnValue=Value} -> Value
    end.

is_ca(#'BasicConstraints'{cA=true}) -> true;
is_ca(_) -> false.

seconds({utcTime, [A,B|Rest]}) ->
    Prefix = case [A,B] < "50" of true -> "20"; false -> "19" end,
    seconds({generalTime, Prefix ++ [A,B|Rest]});
seconds({generalTime, Str}) ->
    <<Y:4/binary, Mo:2/binary, D:2/binary, H:2/binary, M:2/binary, S:2/binary, $Z>> =
        list_to_binary(Str),
    Date = {binary_to_integer(Y), binary_to_integer(Mo), binary_to_integer(D)},
    true = calendar:valid_date(Date),
    Time = {binary_to_integer(H), binary_to_integer(M), binary_to_integer(S)},
    {Hour, Min, Sec} = Time,
    true = Hour >= 0 andalso Hour < 24 andalso Min >= 0 andalso Min < 60 andalso Sec >= 0 andalso Sec < 60,
    calendar:datetime_to_gregorian_seconds({Date, Time}).

valid_local_path(Root, Chain, CRLs) ->
    Path = lists:reverse(lists:takewhile(fun(C) -> C =/= Root end, Chain)),
    case public_key:pkix_path_validation(Root, Path, []) of
        {ok, _} -> map_size(CRLs) =:= 0 orelse check_local_revocation(Root, Path, CRLs);
        {error, _} -> false
    end.

check_local_revocation(_, [], _) -> true;
check_local_revocation(Issuer, [Der|Rest], CRLs) ->
    Cert = public_key:pkix_decode_cert(Der, otp),
    DP = public_key:pkix_dist_point(Cert),
    Tbs = Cert#'OTPCertificate'.tbsCertificate,
    case select(Tbs#'OTPTBSCertificate'.issuer, {CRLs, []}) of
        [] -> false;
        [List] ->
            IssuerFun = fun(_, _, _, _) ->
                {ok, public_key:pkix_decode_cert(Issuer, otp), []}
            end,
            Pairs = [{DP, {List, public_key:der_decode('CertificateList', List)}}],
            valid =:= public_key:pkix_crls_validate(Cert, Pairs, [{issuer_fun, {IssuerFun, []}}])
                andalso check_local_revocation(Der, Rest, CRLs)
    end.

%% OTP consumes the same immutable bundle for incoming and outgoing TLS.
lookup(_, Issuer, Cache) -> select(Issuer, Cache).

select({rdnSequence,_}=Issuer, {CRLs, _}) ->
    case maps:find(public_key:pkix_normalize_name(Issuer), CRLs) of
        {ok, Der} -> [Der];
        error ->
            %% OTP 27 also passes Name records with DER-encoded attributes.
            try public_key:pkix_normalize_name(public_key:der_encode('Name', Issuer)) of
                Name -> maps:values(maps:with([Name], CRLs))
            catch error:_ -> [] end
    end;
select(_, _) -> [].

fresh_crl(_, Der) -> Der.
