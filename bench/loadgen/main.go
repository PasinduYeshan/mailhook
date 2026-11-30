// Command loadgen drives a running mailhook (Go or Rust) with a fixed
// workload and prints throughput and latency as one JSON line.
//
//	loadgen -mode hook -addr 127.0.0.1:7790 -c 32 -n 50000
//	loadgen -mode smtp -addr 127.0.0.1:7725 -c 16 -n 10000
//	loadgen -mode get  -addr 127.0.0.1:7791 -path /mail -c 8 -n 2000
package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const hookBody = `{"messages":[{"destinations":[{"to":"+94771234567"}],"from":"WSO2IS","text":"Your verification code is 482913. It expires in 5 minutes. https://localhost:9443/verify?code=482913&flow=abc"}]}`

const mailBody = `From: "WSO2 Identity Server" <noreply@is.test>
To: user@example.com
Subject: Your one-time code
MIME-Version: 1.0
Content-Type: multipart/alternative; boundary="ALT"

--ALT
Content-Type: text/plain; charset=utf-8

Hi user,

Use the following code to complete your verification:
482913

Or reset your password at https://localhost:9443/accountrecoveryendpoint/reset?confirmation=7f3c&tenant=carbon.super

This code will expire in 5 minutes.
--ALT
Content-Type: text/html; charset=utf-8
Content-Transfer-Encoding: quoted-printable

<html><head><style>p{font-family:sans-serif}</style></head><body>
<h2>Hi user,</h2>
<p>Use the following code to complete your verification:</p>
<p style=3D"font-size:24px"><b>482913</b></p>
<p><a href=3D"https://localhost:9443/accountrecoveryendpoint/reset?confirmatio=
n=3D7f3c&amp;tenant=3Dcarbon.super">Reset password</a></p>
<p>This code will expire in 5 minutes. Questions? <a href=3D"mailto:help@is.test=
">help@is.test</a></p>
</body></html>
--ALT--
`

func main() {
	mode := flag.String("mode", "hook", "hook | smtp | get")
	addr := flag.String("addr", "", "host:port")
	path := flag.String("path", "/sms/send", "HTTP path (hook, get)")
	c := flag.Int("c", 16, "concurrent workers")
	n := flag.Int("n", 10000, "total operations")
	flag.Parse()

	lat := make([]time.Duration, *n)
	var next, errs int64 = -1, 0
	work := func(op func() error) {
		for {
			i := atomic.AddInt64(&next, 1)
			if i >= int64(*n) {
				return
			}
			t := time.Now()
			if err := op(); err != nil {
				atomic.AddInt64(&errs, 1)
			}
			lat[i] = time.Since(t)
		}
	}

	start := time.Now()
	var wg sync.WaitGroup
	for w := 0; w < *c; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			switch *mode {
			case "hook", "get":
				client := &http.Client{Transport: &http.Transport{MaxIdleConnsPerHost: 1, DisableCompression: true}}
				url := "http://" + *addr + *path
				work(func() error {
					var resp *http.Response
					var err error
					if *mode == "hook" {
						resp, err = client.Post(url, "application/json", strings.NewReader(hookBody))
					} else {
						resp, err = client.Get(url)
					}
					if err != nil {
						return err
					}
					io.Copy(io.Discard, resp.Body)
					resp.Body.Close()
					if resp.StatusCode >= 400 {
						return fmt.Errorf("status %d", resp.StatusCode)
					}
					return nil
				})
			case "smtp":
				s, err := dialSMTP(*addr)
				if err != nil {
					fmt.Fprintln(os.Stderr, err)
					os.Exit(1)
				}
				work(s.send)
				s.close()
			}
		}()
	}
	wg.Wait()
	elapsed := time.Since(start)

	sort.Slice(lat, func(i, j int) bool { return lat[i] < lat[j] })
	pct := func(p float64) float64 { return float64(lat[int(p*float64(len(lat)-1))].Microseconds()) / 1000 }
	json.NewEncoder(os.Stdout).Encode(map[string]any{
		"mode": *mode, "ops": *n, "concurrency": *c, "errors": errs,
		"seconds": elapsed.Seconds(), "ops_per_sec": float64(*n) / elapsed.Seconds(),
		"p50_ms": pct(0.50), "p99_ms": pct(0.99), "max_ms": pct(1),
	})
}

type smtpConn struct {
	c  net.Conn
	br *bufio.Reader
}

var crlfMail = []byte(strings.ReplaceAll(mailBody, "\n", "\r\n") + ".\r\n")

func dialSMTP(addr string) (*smtpConn, error) {
	c, err := net.Dial("tcp", addr)
	if err != nil {
		return nil, err
	}
	s := &smtpConn{c: c, br: bufio.NewReader(c)}
	if _, err := s.expect(""); err != nil {
		return nil, err
	}
	_, err = s.expect("EHLO loadgen\r\n")
	return s, err
}

func (s *smtpConn) expect(cmd string) (string, error) {
	if cmd != "" {
		if _, err := io.WriteString(s.c, cmd); err != nil {
			return "", err
		}
	}
	line, err := s.br.ReadString('\n')
	if err != nil {
		return "", err
	}
	if line[0] != '2' && line[0] != '3' {
		return line, fmt.Errorf("smtp: %s", line)
	}
	return line, nil
}

func (s *smtpConn) send() error {
	for _, cmd := range []string{"MAIL FROM:<noreply@is.test>\r\n", "RCPT TO:<user@example.com>\r\n", "DATA\r\n"} {
		if _, err := s.expect(cmd); err != nil {
			return err
		}
	}
	if _, err := s.c.Write(crlfMail); err != nil {
		return err
	}
	line, err := s.br.ReadString('\n')
	if err == nil && !bytes.HasPrefix([]byte(line), []byte("250")) {
		err = fmt.Errorf("smtp: %s", line)
	}
	return err
}

func (s *smtpConn) close() {
	io.WriteString(s.c, "QUIT\r\n")
	s.c.Close()
}
