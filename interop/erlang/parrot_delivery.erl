%% SPDX-License-Identifier: AGPL-3.0-only
%% One authenticated outbound connection, with bounded outstanding calls.
-module(parrot_delivery).
-behaviour(gen_server).
-export([open/3, open/4, deliver_with_ack/5, pending_count/1, pending_bytes/1, close/1]).
-export([init/1, handle_call/3, handle_cast/2, handle_info/2, terminate/2]).

-record(session, {socket, limit, trace, capacity, byte_limit, owner, last_id=0,
                  pending_bytes=0, pending=#{}, monitors=#{}, tail = <<>>}).
-record(request, {caller, monitor, timer, deadline, weight, from=undefined}).

open(Endpoint, Peer, Capacity) when is_integer(Capacity), Capacity >= 1, Capacity =< 4096 ->
    open(Endpoint, Peer, Capacity, Capacity * (1048576 + 4)).

open(Endpoint, Peer, Capacity, ByteLimit)
  when is_integer(Capacity), Capacity >= 1, Capacity =< 4096,
       is_integer(ByteLimit), ByteLimit > 0 ->
    gen_server:start(?MODULE, {self(),Endpoint,Peer,Capacity,ByteLimit}, []).

deliver_with_ack(Session, Path, Key, Payload, Timeout)
  when is_binary(Path), is_binary(Key), is_binary(Payload),
       is_integer(Timeout), Timeout > 0, Timeout =< 16#ffffffff ->
    Deadline = now_ms() + Timeout,
    Parent = parrot_trace:current(),
    Size = 28 + byte_size(Path) + byte_size(Key) + byte_size(Payload),
    case validate_message(Size,Path,Key) of
        ok ->
            case call(Session, {reserve, Size, Parent =/= undefined, Deadline}, Timeout) of
                {ok,Id,Trace} ->
                    {Flags,Body} = case Trace of
                        true -> {16#50, <<Parent/binary,Payload/binary>>};
                        false -> {16#10, Payload}
                    end,
                    Frame = parrot_gw:build_frame(16#13,Flags,Id,Path,Key,Body),
                    call(Session, {send,Id,Frame}, max(0, Deadline-now_ms()));
                Error -> Error
            end;
        Error -> Error
    end.

validate_message(Size,_,_) when Size > 1048576 -> {error,frame_too_large};
validate_message(_,Path,Key) ->
    case Key =/= <<"parrot:durable#v1">> andalso valid_text(Path) andalso valid_text(Key) of
        true -> ok; false -> {error,invalid_message}
    end.
valid_text(B) -> is_binary(unicode:characters_to_binary(B,utf8,utf8)).
now_ms() -> erlang:monotonic_time(millisecond).
pending_count(Session) -> call(Session, pending_count, infinity).
pending_bytes(Session) -> call(Session, pending_bytes, infinity).
close(Session) ->
    case call(Session, close, infinity) of {error,closed} -> ok; Result -> Result end.

call(Session, Request, Timeout) ->
    try gen_server:call(Session, Request, Timeout)
    catch exit:{timeout,_} -> {error,timeout};
          exit:{_,{gen_server,call,_}} -> {error,closed}
    end.

init({Owner,Endpoint,Peer,Capacity,ByteLimit}) ->
    Monitor = monitor(process,Owner),
    try
        {Ssl,Limit,Trace} = parrot_gw:open_delivery_socket(Endpoint,Peer),
        ok = ssl:setopts(Ssl,[{active,once}]),
        {ok,#session{socket=Ssl,limit=Limit,trace=Trace,capacity=Capacity,byte_limit=ByteLimit,owner=Monitor}}
    catch error:Reason -> {stop,Reason} end.

handle_call({reserve, Size, HasParent, Deadline}, {Caller,_}, S) ->
    Trace = HasParent andalso S#session.trace,
    Total = Size + case Trace of true -> 25; false -> 0 end,
    Weight = Total + 4,
    Remaining = Deadline - now_ms(),
    Pending = S#session.pending,
    if Remaining =< 0 -> {reply,{error,timeout},S};
       Total > S#session.limit -> {reply,{error,frame_too_large},S};
       map_size(Pending) >= S#session.capacity -> {reply,{error,overloaded},S};
       Weight + S#session.pending_bytes > S#session.byte_limit -> {reply,{error,overloaded},S};
       S#session.last_id >= 16#ffffffffffffffff -> {reply,{error,id_exhausted},S};
       true ->
           Id = S#session.last_id + 1,
           Mon = monitor(process,Caller),
           Timer = erlang:send_after(Remaining,self(),{expired,Id}),
           Request = #request{caller=Caller,monitor=Mon,timer=Timer,deadline=Deadline,weight=Weight},
           {reply,{ok,Id,Trace},S#session{last_id=Id,pending=Pending#{Id=>Request},
                                          pending_bytes=S#session.pending_bytes+Weight,
                                          monitors=(S#session.monitors)#{Mon=>Id}}}
    end;
handle_call({send,Id,Frame}, From={Caller,_}, S) ->
    Now = now_ms(),
    case maps:find(Id,S#session.pending) of
        {ok,#request{caller=Caller,deadline=D}} when D =< Now ->
            {reply,{error,timeout},finish(Id,{error,timeout},S)};
        {ok,R=#request{caller=Caller,from=undefined}} ->
            case ssl:send(S#session.socket,Frame) of
                ok -> {noreply,S#session{pending=(S#session.pending)#{Id=>R#request{from=From}}}};
                {error,_} -> {stop,normal,{error,closed},S}
            end;
        _ -> {reply,{error,timeout},S}
    end;
handle_call(pending_count, _, S) -> {reply,map_size(S#session.pending),S};
handle_call(pending_bytes, _, S) -> {reply,S#session.pending_bytes,S};
handle_call(close, _, S) -> {stop,normal,ok,S}.

handle_cast(_, S) -> {noreply,S}.
handle_info({ssl,Ssl,Data}, S=#session{socket=Ssl,tail=Tail}) ->
    try consume(<<Tail/binary,Data/binary>>,S) of
        Next ->
            case ssl:setopts(Ssl,[{active,once}]) of
                ok -> {noreply,Next};
                {error,_} -> {stop,normal,Next}
            end
    catch error:_ -> {stop,normal,S} end;
handle_info({ssl_closed,Ssl}, S=#session{socket=Ssl}) -> {stop,normal,S};
handle_info({ssl_error,Ssl,_}, S=#session{socket=Ssl}) -> {stop,normal,S};
handle_info({'DOWN',Mon,process,_,_}, S=#session{owner=Mon}) -> {stop,normal,S};
handle_info({'DOWN',Mon,process,_,_}, S) ->
    case maps:find(Mon,S#session.monitors) of
        {ok,Id} -> {noreply,finish(Id,{error,cancelled},S)};
        error -> {noreply,S}
    end;
handle_info({expired,Id}, S) -> {noreply,finish(Id,{error,timeout},S)};
handle_info(_, S) -> {noreply,S}.

consume(Buf, S) ->
    case parrot_gw:parse_frame_full(Buf,S#session.limit) of
        {more,Rest} -> S#session{tail=binary:copy(Rest)};
        {ok,#{flags:=0,sequence:=0,ft:=Ft,cid:=Id,path:=Path,key:=Key,payload:=Body},Tail} ->
            Next = receipt(Ft,Id,Path,Key,Body,S),
            consume(Tail,Next)
    end.

receipt(3, Id, <<>>, <<>>, <<>>, S) ->
    ok = ssl:send(S#session.socket,parrot_gw:build_frame(4,Id,<<>>,<<>>,<<>>)),
    S;
receipt(16#11, Id, _, <<"parrot:completion#v1">>, <<>>, S) when Id > 0, Id =< S#session.last_id ->
    finish(Id,ok,S);
receipt(16#12, Id, _, <<>>, <<Code:16/little,0:16,Detail/binary>>, S)
  when Id > 0, Id =< S#session.last_id, Code >= 1, Code =< 13 ->
    true = valid_text(Detail),
    finish(Id,{error,{remote,Code,binary:copy(Detail)}},S).

finish(Id, Result, S) ->
    case maps:take(Id,S#session.pending) of
        error -> S;
        {#request{from=From,monitor=Mon,timer=Timer,deadline=Deadline,weight=Weight},Rest} ->
            erlang:cancel_timer(Timer),
            demonitor(Mon,[flush]),
            case From of
                undefined -> ok;
                _ -> gen_server:reply(From,case now_ms() >= Deadline of
                                              true -> {error,timeout}; false -> Result end)
            end,
            S#session{pending=Rest,pending_bytes=S#session.pending_bytes-Weight,
                      monitors=maps:remove(Mon,S#session.monitors)}
    end.

terminate(_, S) -> ssl:close(S#session.socket).
