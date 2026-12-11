%% SPDX-License-Identifier: AGPL-3.0-only
-module(parrot_inbox).
-behaviour(gen_server).
-export([open/3, snapshot/1, close/1]).
-export([init/1, handle_call/3, handle_info/2, handle_cast/2, terminate/2]).

-record(box, {port, owner, transition, limit, opening, worker}).

open(Program, Options, Transition) when is_function(Transition,2), is_map(Options) ->
    try
        #{initial := Initial, max_state := Limit, grants := Grants} = Options,
        true = is_integer(Limit) andalso Limit > 0 andalso Limit =< 1048576,
        true = is_binary(Initial) andalso byte_size(Initial) =< Limit,
        true = is_list(Grants) andalso Grants =/= [] andalso length(Grants) =< 4096,
        Header = maps:from_list([{K,utf8(maps:get(K,Options),4096)} ||
                                 K <- [directory,node,bind,path,tls]]),
        Trace = code:ensure_loaded(parrot_trace) =:= {module,parrot_trace}
                andalso erlang:function_exported(parrot_trace,inbox_scope,2),
        Json = iolist_to_binary(json:encode(Header#{max_state=>Limit,trace_context_v1=>Trace,
                                      grants=>[utf8(G,1024) || G <- Grants]})),
        true = 4 + byte_size(Json) + byte_size(Initial) =< (8 bsl 20),
        Args = {self(),filename:absname(unicode:characters_to_list(Program)),Transition,Limit},
        case gen_server:start(?MODULE,Args,[]) of
            {ok,Box} -> call(Box,{open,[<<(byte_size(Json)):32>>,Json,Initial]});
            Error -> Error
        end
    catch error:_ -> {error,invalid} end;
open(_,_,_) -> {error,invalid}.

utf8(Value,Limit) ->
    Bin = unicode:characters_to_binary(Value),
    true = is_binary(Bin) andalso byte_size(Bin) > 0 andalso byte_size(Bin) =< Limit,
    nomatch = binary:match(Bin,<<0>>),
    Bin.

snapshot(Box) -> call(Box,snapshot).
close(Box) ->
    case call(Box,close) of {error,closed} -> ok; Reply -> Reply end.

call(Box,Request) ->
    try gen_server:call(Box,Request,infinity)
    catch exit:{_,{gen_server,call,_}} -> {error,closed} end.

init({Owner,Program,Transition,Limit}) ->
    process_flag(trap_exit,true),
    Mon = monitor(process,Owner),
    try open_port({spawn_executable,Program},[binary,{packet,4},use_stdio,exit_status]) of
        P -> {ok,#box{port=P,owner=Mon,transition=Transition,limit=Limit}}
    catch error:Why -> {stop,Why} end.

handle_call({open,Packet},From,S=#box{opening=undefined,port=P}) ->
    true = port_command(P,Packet),
    {noreply,S#box{opening=From}};
handle_call(snapshot,_,S=#box{opening=ready,port=P}) ->
    true = port_command(P,<<1>>),
    Reply = receive
        {P,{data,<<1,0,Revision:64,State/binary>>}} -> {ok,Revision,State};
        {P,{data,<<1,Code:8/signed,_/binary>>}} -> {error,reason(Code)};
        {P,{exit_status,_}} -> self() ! retire, {error,closed};
        {'EXIT',P,_} -> self() ! retire, {error,closed}
    end,
    {reply,Reply,S};
handle_call(close,{Caller,_},S=#box{worker=Caller}) -> {reply,{error,in_transition},S};
handle_call(close,_,S=#box{port=P}) ->
    stop_worker(S#box.worker),
    true = port_command(P,<<2>>),
    Reply = receive
        {P,{data,<<2,0>>}} -> ok;
        {P,{data,<<2,Code:8/signed>>}} -> {error,reason(Code)};
        {P,{exit_status,_}} -> {error,closed};
        {'EXIT',P,_} -> {error,closed}
    end,
    {stop,normal,Reply,S#box{worker=undefined}};
handle_call(_,_,S) -> {reply,{error,invalid},S}.

%% The storage worker serializes transitions, including one replay during open.
%% The linked worker lets snapshots and close proceed during a business callback.
handle_info({P,{data,<<4,0,Size:32,State:Size/binary,Envelope/binary>>}},
            S=#box{port=P,worker=undefined}) ->
    start_transition(undefined,State,Envelope,S);
handle_info({P,{data,<<5,0,Parent:25/binary,Size:32,State:Size/binary,Envelope/binary>>}},
            S=#box{port=P,worker=undefined}) ->
    start_transition(Parent,State,Envelope,S);
handle_info({'EXIT',Worker,Result},S=#box{worker=Worker,port=P}) when is_pid(Worker) ->
    Reply = case Result of {transition,Packet} -> Packet; _ -> <<3,1>> end,
    true = port_command(P,Reply),
    {noreply,S#box{worker=undefined}};
handle_info({P,{data,<<0,0,Bound:16>>}},S=#box{port=P,opening=From}) ->
    gen_server:reply(From,{ok,self(),Bound}),
    {noreply,S#box{opening=ready}};
handle_info({P,{data,<<0,Code:8/signed>>}},S=#box{port=P,opening=From}) ->
    gen_server:reply(From,{error,reason(Code)}),
    {stop,normal,S};
handle_info({'DOWN',Mon,process,_,_},S=#box{owner=Mon}) -> {stop,normal,S};
handle_info({P,{exit_status,_}},S=#box{port=P}) -> {stop,normal,S};
handle_info({'EXIT',P,_},S=#box{port=P}) -> {stop,normal,S};
handle_info(retire,S) -> {stop,normal,S};
handle_info(_,S) -> {noreply,S}.

start_transition(Parent,State,Envelope,S=#box{transition=Fun,limit=Limit}) ->
    Msg = message(Envelope),
    Worker = spawn_link(fun() ->
        Apply = fun() -> Fun(State,Msg) end,
        Reply = try case Parent of
            undefined -> Apply();
            _ -> parrot_trace:inbox_scope(Parent,Apply)
        end of
            Next when is_binary(Next), byte_size(Next) =< Limit -> [<<3,0>>,Next];
            _ -> <<3,1>>
        catch _:_ -> <<3,1>> end,
        exit({transition,Reply})
    end),
    {noreply,S#box{worker=Worker}}.

message(<<1,Seq:64/little,A:16/little,B:16/little,C:16/little,D:16/little,E:16/little,
          Source:A/binary,Session:B/binary,Receiver:C/binary,Path:D/binary,Key:E/binary,Body/binary>>) ->
    #{source=>Source,session=>Session,receiver=>Receiver,path=>Path,sequence=>Seq,type_key=>Key,payload=>Body}.

reason(-1) -> invalid;
reason(-2) -> closed;
reason(-4) -> capacity;
reason(-5) -> rejected;
reason(-6) -> storage;
reason(_) -> runtime.

stop_worker(undefined) -> ok;
stop_worker(Worker) ->
    Mon = monitor(process,Worker),
    exit(Worker,kill),
    receive {'DOWN',Mon,process,Worker,_} -> ok end.

handle_cast(_,S) -> {noreply,S}.
terminate(_,#box{port=P,worker=Worker}) ->
    stop_worker(Worker),
    try port_close(P) catch error:badarg -> ok end,
    ok.
