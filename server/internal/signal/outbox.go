package signal

import (
	"errors"
	"sync"
	"time"

	"google.golang.org/protobuf/encoding/protowire"
	"google.golang.org/protobuf/proto"

	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// Messages waiting to be written to one client. Many goroutines send to one
// client (the agent's goroutine sends a viewer its Route, the expiry and policy
// loops send to everybody) and none of them may wait for its network: they put
// the message here and one goroutine at a time writes, in order.
const (
	// A client with this many messages waiting does not read them: disconnected.
	maxQueued = 512
	// The same for their bytes, without the big messages.
	maxQueuedBytes = 1 << 20
	// A big message is an answer to the client's own request (an address book):
	// not counted in maxQueuedBytes, so that a slow line fetching one is not
	// taken for a client that does not read. waitRoom keeps them few.
	bigMessage = 64 << 10
	// waitRoom lets the client's next request in with at most this many waiting.
	roomMessages = 64
)

var (
	errNotReading = errors.New("the client does not read its messages")
	errClosing    = errors.New("the connection is closing")
)

type outbox struct {
	mu    sync.Mutex
	queue [][]byte
	bytes int // of the queued messages that are not big
	big   int // big messages queued
	// A goroutine is writing (writeOut); it ends when the queue is empty.
	writing bool
	// No more messages: the stream ends after the queue (linger), or the
	// connection is over (fail).
	ending bool
	// Told when the queue gets shorter or the connection is over.
	room sync.Cond
}

// roomy tells whether another request of the client may be served (mu held).
func (o *outbox) roomy() bool { return len(o.queue) <= roomMessages && o.big == 0 }

// drop forgets what is queued and takes no more (mu held).
func (o *outbox) drop() {
	o.queue, o.bytes, o.big, o.ending = nil, 0, 0, true
	o.room.Broadcast()
}

// send queues one message, in order after those before, and never waits for the
// client. nil means the client was connected and the message is on its way to
// it, not that it arrived: when the write then fails the connection is closed,
// and setOffline answers the requests it leaves behind. An error means the
// message does not go: not marshalled, connection over, or too many waiting (the
// client does not read: it is disconnected). The message is marshalled before
// returning: the caller may change it afterwards.
func (c *client) send(msg *pb.ServerMessage) error {
	size := proto.Size(msg)
	buf := make([]byte, 0, protowire.SizeVarint(uint64(size))+size)
	buf = protowire.AppendVarint(buf, uint64(size))
	buf, err := proto.MarshalOptions{UseCachedSize: true}.MarshalAppend(buf, msg)
	if err != nil {
		return err
	}
	o := &c.out
	o.mu.Lock()
	if o.ending || c.conn.Context().Err() != nil {
		o.mu.Unlock()
		return errClosing
	}
	if len(o.queue) >= maxQueued || o.bytes >= maxQueuedBytes {
		o.drop()
		o.mu.Unlock()
		_ = c.conn.CloseWithError(0, "messages not read")
		return errNotReading
	}
	o.queue = append(o.queue, buf)
	if len(buf) > bigMessage {
		o.big++
	} else {
		o.bytes += len(buf)
	}
	if !o.writing {
		o.writing = true
		go c.writeOut()
	}
	o.mu.Unlock()
	return nil
}

// writeOut writes the queue until it is empty. A write that takes longer than
// sendTimeout, or fails, closes the connection (after a partial write the
// framing is broken).
func (c *client) writeOut() {
	o := &c.out
	for {
		o.mu.Lock()
		if len(o.queue) == 0 {
			o.writing = false
			if o.ending {
				_ = c.stream.Close()
			}
			o.mu.Unlock()
			return
		}
		buf := o.queue[0]
		o.queue[0] = nil
		o.queue = o.queue[1:]
		if len(buf) > bigMessage {
			o.big--
		} else {
			o.bytes -= len(buf)
		}
		o.room.Broadcast()
		o.mu.Unlock()

		_ = c.stream.SetWriteDeadline(time.Now().Add(c.sendTimeout))
		if _, err := c.stream.Write(buf); err != nil {
			o.mu.Lock()
			o.drop()
			o.writing = false
			o.mu.Unlock()
			_ = c.conn.CloseWithError(0, "write failed")
			return
		}
	}
}

// waitRoom holds the client's next request while the answers to the earlier ones
// wait to be written: a client that asks without reading waits for itself,
// instead of filling its queue. It ends at the latest with the connection (the
// write that holds the queue fails).
func (c *client) waitRoom() {
	o := &c.out
	o.mu.Lock()
	defer o.mu.Unlock()
	for !o.roomy() && !o.ending {
		o.room.Wait()
	}
}

// refuseLinger is how long a refused connection is kept open after its Error,
// so that the Error is delivered before the close (the client closes on it at
// once; one that does not is cut after this).
const refuseLinger = time.Second

// refuse sends a refusal and lets it reach the client before the caller closes
// the connection: CloseWithError drops stream data not yet sent.
func (c *client) refuse(text string) {
	_ = c.send(errorMsg(text, ""))
	c.linger()
}

// linger takes no more messages, ends the stream (FIN) after those queued and
// waits until the client closes the connection, at most refuseLinger. quic-go's
// SendStream.Close must not run concurrently with Write: the goroutine that is
// writing closes the stream itself (writeOut).
func (c *client) linger() {
	o := &c.out
	o.mu.Lock()
	o.ending = true
	o.room.Broadcast()
	if !o.writing {
		_ = c.stream.Close()
	}
	o.mu.Unlock()
	t := time.NewTimer(refuseLinger)
	defer t.Stop()
	select {
	case <-c.conn.Context().Done():
	case <-t.C:
	}
}
