/*
 * Copyright (c) 2017, The Easegress Authors
 * All rights reserved.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package oidcadaptor

import (
	"os"
	"testing"

	"github.com/stretchr/testify/assert"

	"github.com/megaease/easegress/v2/pkg/filters"
	"github.com/megaease/easegress/v2/pkg/logger"
)

func TestMain(m *testing.M) {
	logger.InitNop()
	os.Exit(m.Run())
}

// TestSpecRedirectURI goes through filters.NewSpec, so it checks that a malformed redirectURI is rejected before a
// filter is created from the spec.
func TestSpecRedirectURI(t *testing.T) {
	newSpec := func(redirectURI string) (filters.Spec, error) {
		return filters.NewSpec(nil, "pipeline", map[string]interface{}{
			"name":                  "oidc",
			"kind":                  kindName,
			"clientId":              "id",
			"clientSecret":          "secret",
			"authorizationEndpoint": "https://idp.example.com/authorize",
			"tokenEndpoint":         "https://idp.example.com/token",
			"userinfoEndpoint":      "https://idp.example.com/userinfo",
			"redirectURI":           redirectURI,
		})
	}

	_, err := newSpec("http://[::1")
	assert.ErrorContains(t, err, "invalid redirectURI")

	for _, uri := range []string{"https://app.example.com/oidc/callback", "/oidc/callback"} {
		_, err = newSpec(uri)
		assert.NoError(t, err)
	}
}

func TestInitWithInvalidRedirectURI(t *testing.T) {
	o := &OIDCAdaptor{spec: &Spec{
		AuthorizationEndpoint: "https://idp.example.com/authorize",
		TokenEndpoint:         "https://idp.example.com/token",
		UserInfoEndpoint:      "https://idp.example.com/userinfo",
		RedirectURI:           "http://[::1",
	}}

	assert.NotPanics(t, o.Init)
	assert.Empty(t, o.redirectPath)
}

func TestInitSetsRedirectPath(t *testing.T) {
	o := &OIDCAdaptor{spec: &Spec{
		AuthorizationEndpoint: "https://idp.example.com/authorize",
		TokenEndpoint:         "https://idp.example.com/token",
		UserInfoEndpoint:      "https://idp.example.com/userinfo",
		RedirectURI:           "https://app.example.com/oidc/callback",
	}}

	o.Init()
	assert.Equal(t, "/oidc/callback", o.redirectPath)
}
