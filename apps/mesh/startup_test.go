package main

import (
	"errors"
	"strings"
	"testing"
)

func TestStartupErrorHidesCredentialsAndURLs(t *testing.T) {
	cfg := launchConfig{AuthKey: "test-auth-secret", APIToken: "test-api-secret"}
	message := safeStartupError(errors.New("failed test-auth-secret test-api-secret https://control.example/register/unknown-secret"), cfg)
	for _, secret := range []string{"test-auth-secret", "test-api-secret", "unknown-secret", "control.example"} {
		if strings.Contains(message, secret) {
			t.Fatal("startup error exposed a secret")
		}
	}
	if !strings.Contains(message, "failed") {
		t.Fatal("diagnostic context lost")
	}
}
