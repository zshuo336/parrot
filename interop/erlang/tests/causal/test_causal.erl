-module(test_causal).
-export([run/0,run_disabled/0,run_sampling/1,run_backpressure/0,run_capacity/1,run_batch_modes/0]).
-export([guest_final_export/0,guest_crash_after_reply/0]).

parent(N) -> <<1,N:128,(N+1):64>>.
reject(Fun) ->
    Outcome=try Fun(),returned catch _:_ -> rejected end,
    rejected=Outcome.
check(true,_) -> ok;
check(false,Reason) -> erlang:error(Reason).

run_disabled() ->
    false=code:is_loaded(otel_ctx),P=parent(1),
    P=parrot_trace:scope(P,ask,fun() ->
        undefined=parrot_trace:scope(undefined,tell,fun parrot_trace:current/0),
        P=parrot_trace:current(),P
    end),
    undefined=parrot_trace:current(),
    Big= <<P/binary,(binary:copy(<<7>>,1048576))/binary>>,
    %% Some OTP27 runtimes report bits for heap binaries. Compare against an
    %% independent fixed-size allocation, not a version-specific numeric unit.
    {P,_}=parrot_trace:split(Big),
    Independent=binary:referenced_byte_size(binary:copy(<<0>>,25)),
    true=Independent=:=25 orelse Independent=:=200,
    true=binary:referenced_byte_size(Big)>=1048576,
    Independent=binary:referenced_byte_size(element(1,parrot_trace:split(Big))),
    Independent=binary:referenced_byte_size(parrot_trace:validate(P)),
    io:format("CAUSAL_PARENT_STORAGE logical_bytes=25 independent_measure=~p~n",[Independent]),
    [reject(fun() -> parrot_trace:validate(B) end) || B <- [<<>>,<<0,1:128,2:64>>,<<1,0:128,2:64>>,<<1,1:128,0:64>>,<<P/binary,0>>]],
    io:format("CAUSAL-DISABLED-PASS~n"),ok.

run() ->
    ok=causal_fixture:start_sdk(),
    Tests=[
        {"actual SDK handler records exact parent and child",fun sdk_child/0},
        {"explicit empty context restores SDK and logger state",fun empty_scope/0},
        {"deferred callback captures registration and restores invoking context",fun deferred/0},
        {"handler error ends the SDK span without private exception data",fun panic/0},
        {"target attributes preserve UTF8 and the byte budget",fun target/0},
        {"disabled tracer preserves identity without recording",fun disabled/0},
        {"real TCP ASK TELL and plain requests have isolated handler spans",fun network/0},
        {"real TCP rejects unnegotiated malformed and control trace envelopes",fun network_rejection/0},
        {"real serial component workers retain parents and forward children",fun native_workers/0},
        {"isolated guest records its actual worker callback and retires",fun isolated/0}],
    [begin
        ets:delete_all_objects(parrot_causal_spans),
        try Fun(),io:format("ok ~s~n",[Name])
        catch C:R:S -> io:format("FAIL ~s ~p:~p ~p~n",[Name,C,R,S]),erlang:raise(C,R,S) end
     end || {Name,Fun} <- Tests],
    io:format("CAUSAL-ALL-PASS tests=~p~n",[length(Tests)]),ok.

sdk_child() ->
    P=parent(3),
    <<1,3:128,Child:64>>=parrot_trace:handler(<<"/user/one">>,P,ask,fun parrot_trace:current/0),
    true=Child=/=0 andalso Child=/=4,
    Records=causal_fixture:snapshot(),check(length(Records)=:=1,handler_span_not_exported),
    [#{trace:=3,span:=Child,parent:=4,ended:=Ended,attributes:=Attrs}]=Records,
    check(Ended,handler_span_not_ended),
    <<"Returned">>=maps:get(<<"parrot.outcome">>,Attrs),undefined=parrot_trace:current().

empty_scope() ->
    Old=otel_ctx:get_current(),Metadata=logger:get_process_metadata(),P=parent(5),
    parrot_trace:scope(P,ask,fun() ->
        5=otel_span:trace_id(otel_tracer:current_span_ctx()),
        parrot_trace:scope(undefined,tell,fun() ->
            undefined=parrot_trace:current(),undefined=otel_tracer:current_span_ctx(),
            check(not maps:is_key(otel_trace_id,logger:get_process_metadata()),empty_scope_retained_logger_parent)
        end),
        5=otel_span:trace_id(otel_tracer:current_span_ctx())
    end),
    Old=otel_ctx:get_current(),Metadata=logger:get_process_metadata().

deferred() ->
    P=parent(7),Q=parent(9),
    Fun=parrot_trace:scope(P,ask,fun() -> parrot_trace:capture(fun() ->
        P=parrot_trace:current(),7=otel_span:trace_id(otel_tracer:current_span_ctx()),
        erlang:error(deferred_failure)
    end) end),
    parrot_trace:scope(Q,tell,fun() ->
        reject(Fun),Q=parrot_trace:current(),tell=parrot_trace:operation(),
        9=otel_span:trace_id(otel_tracer:current_span_ctx())
    end),undefined=parrot_trace:current().

panic() ->
    reject(fun() -> parrot_trace:handler(<<"/x">>,parent(11),tell,
        fun() -> erlang:error(<<"private-exception-text">>) end) end),
    [#{ended:=true,status:=Status,attributes:=Attrs}=Span]=causal_fixture:snapshot(),
    <<"Panicked">>=maps:get(<<"parrot.outcome">>,Attrs),check(Status=:=error,panic_status_not_error),
    nomatch=binary:match(term_to_binary(Span),<<"private-exception-text">>),
    undefined=parrot_trace:current(),
    ok=parrot_trace:handler(<<"/x">>,undefined,ask,fun() -> undefined=otel_tracer:current_span_ctx(),ok end),
    1=length(causal_fixture:snapshot()).

target() ->
    Text= <<(binary:copy(<<"a">>,254))/binary,16#1F600/utf8>>,
    ok=parrot_trace:handler(Text,parent(13),ask,fun() -> ok end),
    [#{attributes:=Attrs}]=causal_fixture:snapshot(),
    254=byte_size(maps:get(<<"parrot.target">>,Attrs)),true=maps:get(<<"parrot.target_truncated">>,Attrs),
    ets:delete_all_objects(parrot_causal_spans),
    ok=parrot_trace:handler(<<"prefix",255,"suffix">>,parent(14),ask,fun() -> ok end),
    [#{attributes:=InvalidAttrs}]=causal_fixture:snapshot(),
    <<"prefix">>=maps:get(<<"parrot.target">>,InvalidAttrs),
    true=maps:get(<<"parrot.target_truncated">>,InvalidAttrs).

disabled() ->
    ok=parrot_trace:clear_tracer(),P=parent(15),
    try P=parrot_trace:handler(<<"/x">>,P,tell,fun parrot_trace:current/0),[]=causal_fixture:snapshot()
    after causal_fixture:start_sdk() end.

gateway(Fun,Test) ->
    Parent=self(),{Owner,Mon}=spawn_monitor(fun() ->
        {ok,Port}=parrot_gw:start(0,{127,0,0,1},Fun),Parent!{ready,self(),Port},receive stop -> ok end
    end),
    Port=receive {ready,Owner,P} -> P; {'DOWN',Mon,process,Owner,R} -> erlang:error(R)
         after 5000 -> erlang:error(gateway_start_timeout) end,
    try Test(Port,Owner)
    after
        exit(Owner,kill),receive {'DOWN',Mon,process,Owner,_} -> ok after 5000 -> erlang:error(owner_not_retired) end,
        until(fun() -> whereis(parrot_gw_lease_owner)=:=undefined andalso whereis(parrot_component_runtime)=:=undefined end),
        {error,econnrefused}=gen_tcp:connect("127.0.0.1",Port,[binary,{active,false}],1000)
    end.

connect(Port,Trace) ->
    {ok,S}=gen_tcp:connect("127.0.0.1",Port,[binary,{active,false}],1000),
    Caps=case Trace of true -> 8195; false -> 3 end,
    Body= <<1,4:16/little,"peer",4,4:16/little,Caps:32/little,
            5,4:16/little,1048576:32/little,6,1:16/little,0,7,1:16/little,8>>,
    ok=gen_tcp:send(S,parrot_gw:build_frame(1,1,<<>>,<<>>,Body)),
    {2,1,_,Ack}=read(S),#{capabilities:=Accepted}=parrot_gw:decode_handshake(Ack,true),
    check(Accepted band 8192=/=0,trace_capability_not_advertised),S.

read(S) ->
    {ok,<<N:32/little>>}=gen_tcp:recv(S,4,3000),{ok,Body}=gen_tcp:recv(S,N,3000),
    {ok,Ft,_,Cid,_,Key,Payload,<<>>}=parrot_gw:parse_frame(<<N:32/little,Body/binary>>),
    {Ft,Cid,Key,Payload}.
send(S,Ft,Cid,Path,Key,Parent,Payload) ->
    {Flags,Body}=case Parent of undefined -> {0,Payload}; _ -> {64,<<Parent/binary,Payload/binary>>} end,
    ok=gen_tcp:send(S,parrot_gw:build_frame(Ft,Flags,Cid,Path,Key,Body)).

network() ->
    Fun=fun(_,B) -> {<<"ok">>,term_to_binary({B,parrot_trace:current(),parrot_trace:operation()})} end,
    gateway(Fun,fun(Port,_) ->
        S=connect(Port,true),
        try
            send(S,16#10,2,<<"/x">>,<<"bin:test">>,parent(17),<<0:32/little,42>>),
            {16#11,2,<<"ok">>,Reply}=read(S),{<<42>>,<<1,17:128,Child:64>>,ask}=binary_to_term(Reply,[safe]),
            true=Child=/=18,
            send(S,16#13,3,<<"/x">>,<<"bin:test">>,parent(19),<<43>>),
            send(S,16#10,4,<<"/x">>,<<"bin:test">>,undefined,<<0:32/little,44>>),
            {16#11,4,_,Plain}=read(S),{<<44>>,undefined,ask}=binary_to_term(Plain,[safe]),
            until(fun() -> length(causal_fixture:snapshot())=:=2 end),
            true=lists:any(fun(#{trace:=T,parent:=P}) -> T=:=19 andalso P=:=20 end,causal_fixture:snapshot())
        after gen_tcp:close(S) end
    end).

run_sampling(Ppm) ->
    [reject(fun() -> otel_sampler:new({parrot_trace,Invalid}) end)
     || Invalid <- [-1,1000001,0.5]],
    Edge = 72057521980333899,
    Four = [{0,false},{(1 bsl 55)-1,false},{1 bsl 55,true},{(1 bsl 56)-1,true}],
    Cases = case Ppm of
        0 -> [{N,false} || {N,_} <- Four];
        1 -> [{Edge-1,false},{Edge,true}];
        500000 -> Four;
        1000000 -> [{N,true} || {N,_} <- Four]
    end,
    ok = causal_fixture:start_sdk({parrot_trace,Ppm}),
    Handler = fun(_,Body) ->
        Span = otel_tracer:current_span_ctx(),
        {<<"ok">>,term_to_binary({Body,parrot_trace:current(),otel_span:is_recording(Span)})}
    end,
    gateway(Handler,fun(Port,_) ->
        Socket = connect(Port,true),
        try
            Parent = 16#0303030303030303,
            Observed = [begin
                Trace = (16#f1f1f1f1f1f1f1f1f1 bsl 56) bor Low,
                send(Socket,16#10,Cid,<<"/sampling">>,<<"bin:test">>,
                     <<1,Trace:128,Parent:64>>,<<0:32/little,Cid>>),
                {16#11,Cid,<<"ok">>,Reply} = read(Socket),
                {<<Cid>>,<<1,Trace:128,Child:64>>,Selected} = binary_to_term(Reply,[safe]),
                true = Child =/= 0 andalso Child =/= Parent,
                {Trace,Child,Selected}
            end || {{Low,Selected},Cid} <- lists:zip(Cases,lists:seq(2,1+length(Cases)))],
            Expected = lists:sort([{Trace,Child,Parent,true} || {Trace,Child,true} <- Observed]),
            Actual = lists:sort([{maps:get(trace,S), maps:get(span,S), maps:get(parent,S),
                                  maps:get(ended,S)} || S <- causal_fixture:snapshot()]),
            Expected = Actual,
            io:format("CAUSAL-SAMPLING-PASS ppm=~p replies=~p exported=~p~n",
                      [Ppm,length(Observed),length(Actual)])
        after gen_tcp:close(Socket) end
    end).

run_backpressure() ->
    with_batch_gateway(#{max_queue_size=>1},fun(S,Listener,R) -> backpressure_calls(S,Listener,R) end,
        fun(Total,#{offered:=Count,exported:=Confirmed,rejected:=Rejected,failed:=2,unconfirmed:=1}) ->
            Total = Count,
            Total = Confirmed+Rejected+2+1,
            io:format("CAUSAL-BACKPRESSURE-PASS replies=~p exported=~p rejected=~p failed=2 unconfirmed=1 sdk_stopped=true~n",
                      [Total,Confirmed,Rejected]),ok
        end).

with_batch_gateway(Options,Test,Verify) ->
    {ok,Listener} = gen_tcp:listen(0,[binary,{ip,{127,0,0,1}},{packet,4},{active,false}]),
    {ok,Port} = inet:port(Listener),
    R = parrot_trace_batch:new_receipt(),
    Config = maps:merge(#{receipt=>R,exporter=>{causal_ack_exporter,Port},
                          check_table_size_ms=>60000,scheduled_delay_ms=>60000,
                          exporting_timeout_ms=>4000},Options),
    application:load(opentelemetry),
    ok = application:set_env(opentelemetry,sampler,always_on),
    ok = application:set_env(opentelemetry,processors,[{parrot_trace_batch,Config}]),
    {ok,_} = application:ensure_all_started(opentelemetry),
    ok = parrot_trace:set_tracer(otel_tracer_provider:get_tracer(?MODULE,undefined,undefined)),
    Business = atomics:new(1,[]),
    Handler = fun(_,Body) ->
        N = atomics:add_get(Business,1,1),
        {<<"ok">>,term_to_binary({Body,N,parrot_trace:current()})}
    end,
    try
        gateway(Handler,fun(GatewayPort,_) ->
            S = connect(GatewayPort,true),
            try Test(S,Listener,R)
            after gen_tcp:close(S) end
        end)
    after
        parrot_trace:clear_tracer(),
        ok = application:stop(opentelemetry),
        gen_tcp:close(Listener)
    end,
    false = lists:keymember(opentelemetry,1,application:which_applications()),
    Verify(atomics:get(Business,1),parrot_trace_batch:snapshot(R)).

run_capacity(Limit) ->
    with_batch_gateway(#{max_queue_size=>Limit},fun(S,Listener,R) -> capacity_calls(S,Listener,R,Limit) end,
        fun(29,#{offered:=29,rejected:=Dropped,exported:=Exported,failed:=0,unconfirmed:=2}) ->
            Dropped = 24-Limit,
            Exported = Limit+3,
            io:format("CAUSAL-CAPACITY-PASS limit=~p burst=24 queued=~p replies=29 exported=~p rejected=~p unconfirmed=2~n",
                      [Limit,Limit,Exported,Dropped]),ok
        end).

run_batch_modes() ->
    ok = with_batch_gateway(#{max_queue_size=>0},fun(S,Listener,_) ->
        batch_ask(S,1),
        ok = otel_tracer_provider:force_flush(),
        {error,timeout} = gen_tcp:accept(Listener,50)
    end,fun(1,#{offered:=1,rejected:=1,exported:=0,unconfirmed:=0}) -> ok end),
    ok = with_batch_gateway(#{max_queue_size=>infinity,scheduled_delay_ms=>30,exporting_timeout_ms=>800},
        fun(S,Listener,_) ->
            First = batch_ask(S,1),
            {InFlight,[First]} = receive_batch(Listener),
            Second = batch_ask(S,2),
            %% The processor is stopped below while the scheduled export is unacknowledged.
            spawn_link(fun() ->
                {error,closed} = gen_tcp:recv(InFlight,0,3000),
                {Final,[Second]} = receive_batch(Listener),
                acknowledge(Final,<<"ack">>)
            end)
        end,fun(2,#{offered:=2,exported:=1,rejected:=0,failed:=0,unconfirmed:=1}) -> ok end),
    io:format("CAUSAL-BATCH-MODES-PASS zero=true scheduled=true shutdown_timeout=true final_drain=true~n"),ok.

capacity_calls(S,Listener,R,Limit) ->
    First = batch_ask(S,1),
    {Blocked,[First]} = collect_batch(Listener),
    {ok,{_,Port}} = inet:peername(S),
    Replies = concurrent_asks(Port,lists:seq(2,25)),
    Ordinals = lists:sort([Ordinal || {Ordinal,_} <- Replies]),
    Ordinals = lists:seq(2,25),
    #{offered:=25,exported:=0,rejected:=Dropped,unconfirmed:=Outstanding} = parrot_trace_batch:snapshot(R),
    Dropped = 24-Limit,
    Outstanding = Limit+1,
    ok = otel_tracer_provider:force_flush(),
    {error,closed} = gen_tcp:recv(Blocked,0,9000),
    gen_tcp:close(Blocked),
    {Batch,Ids} = receive_batch(Listener),
    Limit = length(Ids),
    Limit = length(lists:usort(Ids)),
    true = lists:all(fun(Id) -> lists:keymember(Id,2,Replies) end,Ids),
    acknowledge(Batch,<<"ack">>),
    Recovered = batch_ask(S,26),
    {AfterTimeout,[Recovered]} = collect_batch(Listener),
    acknowledge(AfterTimeout,<<"ack">>),
    %% A queued span dies with the processor. Existing tracer handles must
    %% route subsequent calls to the restarted processor and its new queue.
    batch_ask(S,27),
    Name = {parrot_trace_batch,node(),R},
    Old = global:whereis_name(Name),
    exit(Old,kill),
    until(fun() -> Pid = global:whereis_name(Name), is_pid(Pid) andalso Pid =/= Old end),
    Restarted = batch_ask(S,28),
    {AfterRestart,[Restarted]} = collect_batch(Listener),
    acknowledge(AfterRestart,<<"ack">>),
    Final = batch_ask(S,29),
    %% Only provider shutdown can dispatch this last batch.
    spawn_link(fun() ->
        {Last,[Final]} = receive_batch(Listener),
        acknowledge(Last,<<"ack">>)
    end),ok.

concurrent_asks(Port,Requests) ->
    Coordinator = self(),
    Clients = [spawn_link(fun() ->
        Socket = connect(Port,true),
        try
            Coordinator ! {ready,self()},
            receive go -> Coordinator ! {reply,self(),batch_request(Socket,N)} end
        after gen_tcp:close(Socket) end
    end) || N <- Requests],
    [receive {ready,Pid} -> ok after 3000 -> erlang:error(client_start_timeout) end || Pid <- Clients],
    [Pid ! go || Pid <- Clients],
    [receive {reply,Pid,Result} -> Result after 3000 -> erlang:error(client_reply_timeout) end || Pid <- Clients].

backpressure_calls(S,Listener,R) ->
    First = batch_ask(S,1),
    {FirstBatch,[First]} = collect_batch(Listener),
    {Accepted,DroppedAt} = fill_until_rejection(S,R,2,[]),
    true = Accepted =/= [],
    batch_ask(S,DroppedAt+1),
    ok = otel_tracer_provider:force_flush(),
    #{exported:=0,rejected:=2,unconfirmed:=InFlight} = parrot_trace_batch:snapshot(R),
    InFlight = 1+length(Accepted),
    acknowledge(FirstBatch,<<"ack">>),
    {Queued,QueuedIds} = receive_batch(Listener),
    true = lists:sort(Accepted) =:= lists:sort(QueuedIds),
    acknowledge(Queued,<<"ack">>),
    until(fun() -> maps:get(exported,parrot_trace_batch:snapshot(R)) =:= InFlight end),
    Refused = batch_ask(S,DroppedAt+2),
    {RefusedBatch,[Refused]} = collect_batch(Listener),
    acknowledge(RefusedBatch,<<"refuse">>),
    until(fun() -> maps:get(failed,parrot_trace_batch:snapshot(R)) =:= 1 end),
    Closed = batch_ask(S,DroppedAt+3),
    {ClosedBatch,[Closed]} = collect_batch(Listener),
    gen_tcp:close(ClosedBatch),
    until(fun() -> maps:get(failed,parrot_trace_batch:snapshot(R)) =:= 2 end),
    TimedOut = batch_ask(S,DroppedAt+4),
    {TimedOutBatch,[TimedOut]} = collect_batch(Listener),
    %% No acknowledgement. The SDK kills its exporting worker at its own deadline.
    {error,closed} = gen_tcp:recv(TimedOutBatch,0,9000),
    gen_tcp:close(TimedOutBatch).

fill_until_rejection(S,R,N,Accepted) when N =< 100 ->
    Id = batch_ask(S,N),
    case maps:get(rejected,parrot_trace_batch:snapshot(R)) of
        1 -> {Accepted,N};
        0 -> receive after 2 -> ok end,fill_until_rejection(S,R,N+1,[Id|Accepted])
    end.

batch_ask(S,N) ->
    {N,Id} = batch_request(S,N),
    Id.

batch_request(S,N) ->
    Cid = N+1,
    send(S,16#10,Cid,<<"/pressure">>,<<"bin:test">>,parent(N),<<0:32/little,N>>),
    {16#11,Cid,<<"ok">>,Reply} = read(S),
    {<<N>>,Ordinal,<<1,N:128,Child:64>>} = binary_to_term(Reply,[safe]),
    true = Child =/= 0 andalso Child =/= N+1,
    {Ordinal,{N,Child,N+1}}.

collect_batch(Listener) ->
    ok = otel_tracer_provider:force_flush(),
    receive_batch(Listener).

receive_batch(Listener) ->
    {ok,Batch} = gen_tcp:accept(Listener,3000),
    {ok,Body} = gen_tcp:recv(Batch,0,3000),
    {Batch,binary_to_term(Body,[safe])}.

acknowledge(Socket,Reply) ->
    ok = gen_tcp:send(Socket,Reply),
    {error,closed} = gen_tcp:recv(Socket,0,3000),
    gen_tcp:close(Socket).

network_rejection() ->
    Observer=self(),Fun=fun(_,_) -> Observer!unexpected_dispatch,{<<"ok">>,<<>>} end,
    gateway(Fun,fun(Port,_) ->
        P=parent(21),
        [begin
            S=connect(Port,Negotiated),
            try ok=gen_tcp:send(S,parrot_gw:build_frame(Ft,64,2,<<"/x">>,<<"bin:test">>,Body)),
                {error,closed}=gen_tcp:recv(S,0,2000)
            after gen_tcp:close(S) end
         end || {Negotiated,Ft,Body} <- [
            {false,16#10,<<P/binary,0:32>>},{true,3,P},{true,16#11,P},{true,16#20,P},
            {true,16#10,<<1>>},{true,16#10,<<0,1:128,2:64,0:32>>},
            {true,16#10,<<1,0:128,2:64,0:32>>},{true,16#10,<<1,1:128,0:64,0:32>>}]],
        receive unexpected_dispatch -> erlang:error(rejected_frame_executed) after 0 -> ok end
    end).

native_workers() ->
    gateway(fun parrot_gw:service/3,fun(Port,Owner) ->
        ok=parrot_component_runtime:ensure(Owner),
        [begin {deployed,[Path]}=parrot_component_runtime:deploy(Name,<<"1">>,[Path],fun() -> causal_fixture end,<<>>) end
         || {Name,Path} <- [{<<"first">>,<<"/user/first">>},{<<"next">>,<<"/user/next">>}]],
        S=connect(Port,true),
        try
            send(S,16#10,2,<<"/user/first">>,<<"forward">>,parent(23),<<0:32/little,"/user/next">>),
            {16#11,2,_,B}=read(S),Value=binary_to_term(B,[safe]),
            check(case Value of {<<1,23:128,_:64>>,#{parent:= <<1,23:128,_:64>>}} -> true; _ -> false end,
                  component_parent_not_forwarded),
            {<<1,23:128,First:64>>,#{parent:= <<1,23:128,Next:64>>,worker:=Worker}}=Value,
            true=First=/=Next,true=Worker=/=self(),
            Spans=causal_fixture:snapshot(),2=length(Spans),
            true=lists:any(fun(#{span:=ID,parent:=P}) -> ID=:=Next andalso P=:=First end,Spans),
            send(S,16#10,3,<<"/user/first">>,<<"panic">>,parent(25),<<0:32>>),
            {16#12,3,_,_}=read(S),
            send(S,16#10,4,<<"/user/first">>,<<"inspect">>,undefined,<<0:32>>),
            {16#11,4,_,Plain}=read(S),#{parent:=undefined}=binary_to_term(Plain,[safe]),
            3=length(causal_fixture:snapshot())
        after gen_tcp:close(S) end
    end).

isolated() ->
    Artifact=list_to_binary(os:getenv("PARROT_CAUSAL_ARTIFACT")),
    gateway(fun parrot_gw:service/3,fun(Port,_) ->
        {deployed,[<<"/user/guest">>]}=parrot_gw:admin_deploy({<<"guest">>,<<"1">>,
            {beam,<<"causal_fixture">>,<<"file://",Artifact/binary>>},singleton,<<>>}),
        S=connect(Port,true),
        try
            send(S,16#10,2,<<"/user/guest">>,<<"inspect">>,parent(27),<<0:32>>),
            {16#11,2,_,B}=read(S),Reply=binary_to_term(B,[safe]),
            check(case Reply of #{parent:= <<1,27:128,_:64>>} -> true; _ -> false end,guest_parent_not_forwarded),
            #{parent:= <<1,27:128,Child:64>>,os_pid:=OS}=Reply,
            true=Child=/=28,true=OS=/=list_to_binary(os:getpid()),
            send(S,16#10,3,<<"/user/guest">>,<<"snapshot">>,undefined,<<0:32>>),
            {16#11,3,_,Records}=read(S),[#{trace:=27,span:=Child,parent:=28,ended:=true}]=binary_to_term(Records,[safe]),
            []=causal_fixture:snapshot(),
            [{_,_,_,{owned,{isolated,Host},_}}]=ets:lookup(parrot_admin_components,<<"guest">>),
            #{dir:=Dir,os_pid:=HostOS}=parrot_beam_host:describe(Host),
            OS=list_to_binary(HostOS),check(os_pid_alive(OS),guest_os_process_not_observed_alive),
            stopped=parrot_gw:admin_stop(<<"/user/guest">>),false=is_process_alive(Host),false=filelib:is_dir(Dir),
            0=ets:info(parrot_beam_hosts,size),
            until(fun() -> not os_pid_alive(OS) end),
            io:format("GUEST_OS_RETIRED pid=~s~n",[OS])
        after gen_tcp:close(S) end
    end).

guest_final_export() ->
    [guest_final_export(Mode) || Mode <- [ack,refuse,timeout,replace,cleanup_retry]],
    io:format("GUEST-FINAL-EXPORT-PASS~n"),ok.

guest_final_export(Mode) ->
    Artifact=list_to_binary(os:getenv("PARROT_CAUSAL_ARTIFACT")),
    {ok,L}=gen_tcp:listen(0,[binary,{ip,{127,0,0,1}},{packet,4},{active,false}]),
    {ok,Collector}=inet:port(L),
    Deploy=fun(Version) ->
        parrot_gw:admin_deploy({<<"guest">>,Version,
            {beam,<<"causal_fixture">>,<<"file://",Artifact/binary>>},{pool,2},<<"batch",Collector:16,800:16>>})
    end,
    try gateway(fun parrot_gw:service/3,fun(Port,_) ->
        {deployed,[First,Last]}=Deploy(<<"1">>),
        [{_,_,_,{owned,{isolated,Host},_}}]=ets:lookup(parrot_admin_components,<<"guest">>),
        #{dir:=Dir,os_pid:=Pid}=parrot_beam_host:describe(Host), OS=list_to_binary(Pid),
        S=connect(Port,true),
        try
            A=guest_identity(S,First,80),
            stopped=parrot_gw:admin_stop(First),
            true=os_pid_alive(OS),true=filelib:is_dir(Dir),
            B=guest_identity(S,Last,81),
            {error,timeout}=gen_tcp:accept(L,50),
            [{_,Host,Guard,_,_,_}]=ets:tab2list(parrot_beam_hosts),
            case Mode of cleanup_retry -> true=erlang:suspend_process(Guard); _ -> ok end,
            Self=self(),
            Caller=spawn_link(fun() ->
                Result=case Mode of
                    replace -> Deploy(<<"2">>);
                    _ -> parrot_gw:admin_drain(Last,3000)
                end,
                Self ! {self(),Result}
            end),
            {Socket,Spans}=receive_batch(L),
            [A,B]=lists:sort(Spans),
            receive {Caller,Early} -> error({management_ack_before_export,Early}) after 40 -> ok end,
            case Mode of
                ack -> acknowledge(Socket,<<"ack">>);
                timeout -> {error,closed}=gen_tcp:recv(Socket,0,5000), gen_tcp:close(Socket);
                _ -> acknowledge(Socket,<<"refuse">>)
            end,
            Initial=receive {Caller,Value} -> Value after 22000 -> error(management_timeout) end,
            Reply=case Mode of
                cleanup_retry ->
                    {failed,_,Message}=Initial,
                    {_,_}=binary:match(Message,<<"cleanup_pending">>),
                    true=is_process_alive(Host),true=filelib:is_dir(Dir),false=os_pid_alive(OS),
                    true=erlang:resume_process(Guard),
                    parrot_gw:admin_stop(Last);
                _ -> Initial
            end,
            case {Mode,Reply} of
                {ack,{drained_reply,1,0}} -> ok;
                {replace,{failed,_,Why}} -> {_,_}=binary:match(Why,<<"replacement_retired_with_errors">>);
                {timeout,{failed,_,Why}} -> {_,_}=binary:match(Why,<<"{guest_export_incomplete,0,0,2}">>);
                {M,{failed,_,Why}} when M=:=refuse; M=:=cleanup_retry ->
                    {_,_}=binary:match(Why,<<"{guest_export_incomplete,0,2,0}">>)
            end,
            []=ets:lookup(parrot_admin_components,<<"guest">>),
            {failed,_,<<"component not found">>}=parrot_gw:admin_stop(Last),
            false=os_pid_alive(OS),false=filelib:is_dir(Dir),0=ets:info(parrot_beam_hosts,size),
            io:format("GUEST_FINAL mode=~p spans=~p reply=~p released=true~n",[Mode,Spans,Reply])
        after gen_tcp:close(S) end
    end) after gen_tcp:close(L) end.

guest_identity(S,Path,N) ->
    send(S,16#10,N,Path,<<"identity">>,parent(N),<<0:32>>),
    {16#11,N,_,<<1,N:128,Child:64>>}=read(S),
    true=Child=/=0 andalso Child=/=N+1,
    {N,Child,N+1}.

guest_crash_after_reply() ->
    Ledger=os:getenv("PARROT_CAUSAL_CRASH_LEDGER"),
    ok=file:write_file(Ledger,<<>>,[exclusive]),
    guest_crash_after_reply(Ledger,drain,90),
    guest_crash_after_reply(Ledger,stop,92),
    guest_crash_after_reply(Ledger,drain_during_exit,94),
    io:format("GUEST-CRASH-AFTER-REPLY-PASS~n"),ok.

guest_crash_after_reply(Ledger,Mode,N) ->
    {ok,Before}=file:read_file(Ledger),
    Artifact=list_to_binary(os:getenv("PARROT_CAUSAL_ARTIFACT")),
    {ok,L}=gen_tcp:listen(0,[binary,{ip,{127,0,0,1}},{packet,4},{active,false}]),
    {ok,Collector}=inet:port(L),
    try gateway(fun parrot_gw:service/3,fun(Port,_) ->
        {deployed,[Path]}=parrot_gw:admin_deploy({<<"guest">>,<<"1">>,
            {beam,<<"causal_fixture">>,<<"file://",Artifact/binary>>},singleton,<<"batch",Collector:16,1000:16>>}),
        [{_,_,_,{owned,{isolated,Host},Entries}}]=ets:lookup(parrot_admin_components,<<"guest">>),
        #{pid:=Gate}=maps:get(Path,Entries),
        #{peer:=Peer,dir:=Dir,os_pid:=Pid}=parrot_beam_host:describe(Host),
        S=connect(Port,true),
        try
            First=guest_commit(S,Path,N),
            ok=peer:call(Peer,otel_tracer_provider,force_flush,[]),
            {Batch,[{N,Span,Parent}]}=receive_batch(L),
            <<1,N:128,Span:64>>=First,Parent=N+1,
            acknowledge(Batch,<<"ack">>),
            Last=guest_commit(S,Path,N+1),
            Expected= <<Before/binary,First/binary,Last/binary>>,
            {ok,Expected}=file:read_file(Ledger),
            {error,timeout}=gen_tcp:accept(L,50),
            case Mode of drain_during_exit -> ok=sys:suspend(Host); _ -> ok end,
            peer:cast(Peer,erlang,halt,[17]),
            until(fun() -> not is_process_alive(Peer) andalso not os_pid_alive(list_to_binary(Pid)) end),
            Reply=case Mode of
                drain_during_exit ->
                    Self=self(),
                    Drainer=spawn_link(fun() -> Self ! {self(),parrot_gw:admin_drain(Path,3000)} end),
                    try until(fun() -> not is_process_alive(Gate) end)
                    after ok=sys:resume(Host) end,
                    receive {Drainer,Result} -> Result after 10000 -> error(drain_timeout) end;
                _ ->
                    until(fun() -> not is_process_alive(Host) andalso not is_process_alive(Gate) end),
                    {status_reply,[{Path,<<"failed">>,_}]}=parrot_gw:admin_status(Path),
                    case Mode of drain -> parrot_gw:admin_drain(Path,3000); stop -> parrot_gw:admin_stop(Path) end
            end,
            io:format("GUEST_CRASH mode=~p commits=~p confirmed=~p management=~p~n",[Mode,[First,Last],First,Reply]),
            case Mode of stop -> stopped=Reply; _ -> {drained_reply,0,1}=Reply end,
            until(fun() -> not is_process_alive(Host) andalso not filelib:is_dir(Dir)
                           andalso ets:info(parrot_beam_hosts,size)=:=0 end),
            []=ets:lookup(parrot_admin_components,<<"guest">>),
            {failed,_,<<"component not found">>}=parrot_gw:admin_stop(Path),
            {ok,Expected}=file:read_file(Ledger),
            {error,timeout}=gen_tcp:accept(L,50)
        after gen_tcp:close(S) end
    end) after gen_tcp:close(L) end.

guest_commit(S,Path,N) ->
    send(S,16#10,N,Path,<<"commit">>,parent(N),<<0:32>>),
    {16#11,N,<<"committed">>,Id = <<1,N:128,Child:64>>}=read(S),
    true=Child=/=0 andalso Child=/=N+1,
    Id.

os_pid_alive(Pid) ->
    true=binary_to_integer(Pid)>1,
    Port=open_port({spawn_executable,"/bin/kill"},[binary,exit_status,stderr_to_stdout,
                   {args,["-0",binary_to_list(Pid)]}]),
    probe_status(Port).
probe_status(Port) ->
    receive
        {Port,{data,_}} -> probe_status(Port);
        {Port,{exit_status,0}} -> true;
        {Port,{exit_status,1}} -> false;
        {Port,{exit_status,Code}} -> erlang:error({os_probe_failed,Code})
    after 1000 -> try port_close(Port) catch _:_ -> ok end,erlang:error(os_probe_timeout)
    end.

until(Fun) -> until(Fun,erlang:monotonic_time(millisecond)+5000).
until(Fun,Deadline) ->
    case Fun() of true -> ok; false ->
        case erlang:monotonic_time(millisecond)<Deadline of
            true -> receive after 5 -> ok end,until(Fun,Deadline);
            false -> erlang:error(condition_timeout)
        end
    end.
